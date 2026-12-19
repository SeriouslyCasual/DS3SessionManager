//! What the window shows from a snapshot, as one number: the waker thread
//! asks for a frame only when that number changes (`mod.rs`, Overhead).
//!
//! A frame costs a few milliseconds; most snapshots change nothing that is
//! drawn (a ping of 42.3 ms and one of 41.8 ms both read "42 ms"). So for
//! the state the window is in during play, the Session page with no panel,
//! no row expanded, no menu open and the rows not in graph mode ([`View`]),
//! [`digest`] hashes exactly what that page and the frame around it show,
//! after the drawing code's own rounding: the rows as `rows::rows` makes
//! them, the strips, the title bar's status, the footer, the Blocks tab's
//! count, the avatars that have arrived, the alerts that raise toasts and
//! the finished thorough check (its toast), and with the actions the Leave
//! button's state and the results that raise toasts. In any other state
//! there is no digest and every snapshot is drawn, as before.
//!
//! [`Pacer`] decides per snapshot: a frame when the digest changed, when
//! there is none, and at least every [`SAFETY_NET`] while the window is
//! shown, so a value missed here never stays stale for long. Texts that
//! change with the clock alone keep themselves current: toasts and row
//! fades ask for their own frames, the armed Leave button too; the
//! clock-like texts of the precise state ("No data arriving for 14 s",
//! "stalled together 4 s ago") come from the snapshot and are hashed.

use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::discriminant;
use std::time::{Duration, Instant};

use super::rows::{self, RowView};
use super::toasts;
use crate::config::{LeadName, RowMode};
use crate::view::{Phase, Snapshot};

/// The longest a shown window goes without a frame while snapshots arrive,
/// whatever the digest says.
pub const SAFETY_NET: Duration = Duration::from_secs(5);

/// What the window draws in its last frame, as far as the digest needs it.
/// The window puts it in the shared state each frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    /// What is drawn follows from the snapshot alone, as [`digest`] knows
    /// it: the Session page, no Details panel, no row expanded, no menu
    /// open, rows not in graph mode.
    pub precise: bool,
    /// The rows' mode and which name leads, as the settings have them.
    pub mode: RowMode,
    pub lead: LeadName,
}

impl Default for View {
    /// Nothing drawn yet: every snapshot is drawn.
    fn default() -> Self {
        View {
            precise: false,
            mode: RowMode::default(),
            lead: LeadName::default(),
        }
    }
}

/// Feeds formatted text into a hasher, so a figure is hashed exactly as
/// the drawing code writes it, with no string made.
struct HashText<'a, H: Hasher>(&'a mut H);

impl<H: Hasher> fmt::Write for HashText<'_, H> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

/// Hash `args` as text, then a separator (so "4" "21" and "42" "1" differ).
fn text(h: &mut impl Hasher, args: fmt::Arguments<'_>) {
    // Writing into a hasher cannot fail.
    let _ = HashText(h).write_fmt(args);
    h.write_u8(0xff);
}

/// The number for what the window shows from `s`, with `check_at` the time
/// of the last finished thorough check (its toast); `None` when `view` is
/// not the precise state (every snapshot is then drawn).
pub fn digest(s: &Snapshot, check_at: Option<i128>, view: View) -> Option<u64> {
    if !view.precise || view.mode == RowMode::Graph {
        return None;
    }
    let mut h = DefaultHasher::new();
    discriminant(&view.mode).hash(&mut h);
    discriminant(&view.lead).hash(&mut h);
    discriminant(&s.phase).hash(&mut h);
    s.steam_missing.hash(&mut h);
    check_at.hash(&mut h);
    // Everything else shows only while a session is monitored (the
    // waiting screens follow from the phase alone; an error or the end of
    // the run asks for its own frame).
    if s.phase != Phase::Running {
        return Some(h.finish());
    }
    // The title bar.
    let status = super::running_status(s);
    (&status.strong, &status.rest).hash(&mut h);
    // The rows, as the Session page has them with none shown in full.
    let rows = rows::rows(s, view.lead, &|_| false);
    rows.len().hash(&mut h);
    for row in &rows {
        hash_row(&mut h, row, view.mode);
    }
    rows::strips(s).hash(&mut h);
    // The avatars Steam has given: each one's arrival is drawn.
    for p in &s.peers {
        (p.steam_id, p.avatar.is_some()).hash(&mut h);
    }
    // The footer, and the temporary blocks behind the Blocks tab's count.
    let (items, remark) = super::footer_of(Some(s));
    for item in &items {
        (&item.label, &item.value, item.warn).hash(&mut h);
    }
    remark.hash(&mut h);
    for t in &s.temp_blocks {
        (t.who.steam_id, discriminant(&t.state)).hash(&mut h);
    }
    // The alerts that raise toasts (raised in the frame that sees them).
    for a in &s.alerts {
        toasts::identity(a).hash(&mut h);
    }
    #[cfg(feature = "actions")]
    {
        // The Leave button in the bar, and the results that raise toasts.
        let a = &s.actions;
        match &a.state {
            Ok(sw) => (0u8, sw.auto_refresh, sw.game_leave).hash(&mut h),
            Err(why) => (1u8, why).hash(&mut h),
        }
        (&a.leave_not_ready, a.leaving_by_game, s.leaving.is_some()).hash(&mut h);
        a.last_refresh.as_ref().map(|r| r.at_ns).hash(&mut h);
        a.last_leave.as_ref().map(|r| r.at_ns).hash(&mut h);
    }
    Some(h.finish())
}

/// Hash what a folded Session row shows in `mode` (`session.rs`): its
/// words, marks and tooltips, the figures as they are written. Every field
/// is named, so a new one cannot be forgotten here.
fn hash_row(h: &mut impl Hasher, row: &RowView, mode: RowMode) {
    let RowView {
        key,
        steam_id,
        lead,
        second,
        initials,
        character,
        place,
        place_tip,
        place_muted,
        badges,
        ping,
        ping_tone,
        unstable,
        jitter_ms,
        loss_pct,
        loss_resent,
        path,
        lines,
        quiet,
        steam_name,
        character_name,
        met,
        id_altered,
        sheet,
    } = row;
    (key, steam_id, lead, second, initials).hash(h);
    if let Some(c) = character {
        (
            c.side,
            &c.side_label,
            c.level,
            &c.level_wrong,
            &c.covenant,
            c.covenant_picture,
        )
            .hash(h);
    }
    (place, place_tip, place_muted).hash(h);
    for b in badges {
        (&b.text, b.tone, &b.tip).hash(h);
    }
    // The ping figure, as `session::ping` writes it.
    match ping {
        Some(ms) => text(h, format_args!("{ms:.0}")),
        None => h.write_u8(0),
    }
    (ping_tone, unstable).hash(h);
    // Jitter and loss show in their own columns (Detailed) and in the
    // "unstable" mark's tooltip.
    if mode == RowMode::Detailed || *unstable {
        match jitter_ms {
            Some(j) => {
                text(h, format_args!("{j:.0}"));
                rows::jitter_high(*j).hash(h);
            }
            None => h.write_u8(0),
        }
        match loss_pct {
            Some(l) => {
                text(h, format_args!("{l:.0}"));
                rows::loss_high(*l).hash(h);
            }
            None => h.write_u8(0),
        }
        loss_resent.hash(h);
    }
    if let Some(p) = path {
        (p.path, &p.text, &p.tip).hash(h);
    }
    for l in lines {
        (l.bad, &l.text).hash(h);
    }
    // The names messages and menus use; earlier meetings; the sheet (made
    // only for rows shown in full, so none here).
    (quiet, steam_name, character_name, met, id_altered).hash(h);
    sheet.is_some().hash(h);
}

/// The waker's side of the decision: the digest it last asked a frame for
/// and when.
#[derive(Debug, Default)]
pub struct Pacer {
    last: Option<u64>,
    asked: Option<Instant>,
}

impl Pacer {
    /// Whether the snapshot that arrived at `now`, with `digest` (`None`:
    /// not the precise state), is to be drawn. Never while `minimised`;
    /// the first snapshot after that always is.
    pub fn wants(&mut self, minimised: bool, digest: Option<u64>, now: Instant) -> bool {
        if minimised {
            self.last = None;
            return false;
        }
        let due = self
            .asked
            .is_none_or(|t| now.saturating_duration_since(t) >= SAFETY_NET);
        let want = digest.is_none() || digest != self.last || due;
        if want {
            self.last = digest;
            self.asked = Some(now);
        }
        want
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SteamId;
    use crate::view::{Alert, AvatarImage, BlockedBy, ProbeView, TempBlockView, Who};
    use rows::tests_support::{peer, summary};

    const PRECISE: View = View {
        precise: true,
        mode: RowMode::Simple,
        lead: LeadName::Character,
    };

    fn probe(ms: Option<f64>) -> Option<ProbeView> {
        Some(ProbeView {
            median_ms: ms,
            lost: 0,
            sent: 30,
            newest: [None; ProbeView::NEWEST],
        })
    }

    fn session() -> Snapshot {
        let mut s = Snapshot {
            phase: Phase::Running,
            peers: vec![peer(7, "Ashen Kestrel"), peer(8, "Pale Lantern")],
            ..Snapshot::default()
        };
        s.own.router = probe(Some(1.2));
        s.own.relay = probe(Some(18.4));
        s
    }

    fn who(id: u64) -> Who {
        Who {
            steam_id: SteamId(id),
            name: None,
        }
    }

    fn d(s: &Snapshot) -> Option<u64> {
        digest(s, None, PRECISE)
    }

    #[test]
    fn what_is_not_shown_leaves_the_digest_alone() {
        let a = session();
        assert!(d(&a).is_some());
        let mut b = a.clone();
        // A packet rate, a new measurement and a ping that still reads
        // "42 ms".
        b.peers[0].pps_in = Some(31.0);
        b.peers[0].rtt = Some(summary(42.4, 11, 44.0));
        b.peers[1].rtt = Some(summary(41.6, 12, 39.0));
        // Jitter and loss are not shown in the simple mode of a steady row.
        b.peers[0].jitter_ms = Some(4.0);
        assert_eq!(d(&a), d(&b));
        // The thorough check's toast counts on every page.
        assert_ne!(digest(&a, None, PRECISE), digest(&a, Some(5), PRECISE));
    }

    #[test]
    fn a_shown_change_changes_the_digest() {
        let a = session();
        let base = d(&a);
        let changed = |f: &dyn Fn(&mut Snapshot)| {
            let mut s = a.clone();
            f(&mut s);
            d(&s)
        };
        // The ping as written.
        assert_ne!(
            base,
            changed(&|s| s.peers[0].rtt = Some(summary(43.0, 11, 43.0)))
        );
        // A new alert line, and the seconds of one.
        let unseen = |secs| Alert::Unseen { who: who(8), secs };
        assert_ne!(base, changed(&|s| s.alerts.push(unseen(12))));
        let mut s = a.clone();
        s.alerts.push(unseen(12));
        let twelve = d(&s);
        s.alerts[0] = unseen(13);
        assert_ne!(twelve, d(&s));
        // A blocked player: a line and a toast.
        assert_ne!(
            base,
            changed(&|s| s.alerts.push(Alert::Blocked {
                who: who(7),
                by: BlockedBy::Steam,
                rules: 0,
                waiting: false,
            }))
        );
        // A player joining and one leaving (the bar's count, a row).
        assert_ne!(base, changed(&|s| s.peers.push(peer(9, "Hollow Tide"))));
        assert_ne!(base, changed(&|s| s.peers.truncate(1)));
        // The footer's figures.
        assert_ne!(base, changed(&|s| s.own.relay = probe(Some(19.0))));
        // A temporary block (the footer's remark, the Blocks tab's count).
        assert_ne!(
            base,
            changed(&|s| s.temp_blocks.push(TempBlockView {
                who: who(9),
                state: crate::tempblock::Stage::OnSteam,
                since_ns: 0,
            }))
        );
        // An avatar arriving.
        assert_ne!(
            base,
            changed(&|s| {
                s.peers[0].avatar = Some(std::sync::Arc::new(AvatarImage {
                    width: 1,
                    height: 1,
                    rgba: vec![0; 4],
                }))
            })
        );
        // The phase (the waiting screens, the bar).
        assert_ne!(base, changed(&|s| s.phase = Phase::GameExited));
        // A router figure that still reads "1 ms" is no change.
        assert_eq!(base, changed(&|s| s.own.router = probe(Some(1.3))));
        // In the detailed mode, the jitter as written.
        let detailed = View {
            mode: RowMode::Detailed,
            ..PRECISE
        };
        let mut b = a.clone();
        b.peers[0].jitter_ms = Some(4.0);
        assert_ne!(digest(&a, None, detailed), digest(&b, None, detailed));
    }

    #[cfg(feature = "game")]
    #[test]
    fn the_role_in_the_bar_changes_the_digest() {
        use crate::game::SessionRole;
        let a = session();
        let mut b = a.clone();
        b.session_role = Some(SessionRole::Host);
        assert_ne!(d(&a), d(&b));
    }

    #[test]
    fn outside_the_precise_state_every_snapshot_is_drawn() {
        let s = session();
        let off = View {
            precise: false,
            ..PRECISE
        };
        assert_eq!(digest(&s, None, off), None);
        let graph = View {
            mode: RowMode::Graph,
            ..PRECISE
        };
        assert_eq!(digest(&s, None, graph), None);
        let mut p = Pacer::default();
        let t = Instant::now();
        assert!(p.wants(false, None, t));
        assert!(p.wants(false, None, t + Duration::from_millis(500)));
    }

    #[test]
    fn the_pacer_draws_changes_and_at_least_every_few_seconds() {
        let mut p = Pacer::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // The first snapshot, then the same one again.
        assert!(p.wants(false, Some(1), at(0)));
        assert!(!p.wants(false, Some(1), at(500)));
        // A change.
        assert!(p.wants(false, Some(2), at(1000)));
        assert!(!p.wants(false, Some(2), at(5500)));
        // The safety net, counted from the last frame asked for.
        assert!(p.wants(false, Some(2), at(6000)));
        assert!(!p.wants(false, Some(2), at(6500)));
        // Minimised: nothing; shown again: the next snapshot is drawn.
        assert!(!p.wants(true, Some(3), at(7000)));
        assert!(p.wants(false, Some(2), at(7500)));
        // Leaving the precise state and coming back draws once more.
        assert!(p.wants(false, None, at(8000)));
        assert!(p.wants(false, Some(2), at(8500)));
        assert!(!p.wants(false, Some(2), at(9000)));
    }
}
