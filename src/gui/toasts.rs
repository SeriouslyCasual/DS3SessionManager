//! The toasts at the bottom right, and the alerts that raise them.
//!
//! A [`Stack`] owns the toasts. It shows at most [`SHOWN_MAX`] at once;
//! the rest wait in a queue and come up as places free, so nothing leaves
//! unseen, and a waiting toast's time starts when it is first shown. A
//! toast leaves when its time is up ([`TOAST_S`], or [`TOAST_WITH_ACTION_S`]
//! with an action) or when one of its actions is pressed. A sticky toast
//! asks for a decision and has no time: it stays until an action on it is
//! pressed, and always offers "Dismiss". A toast carrying the identity of
//! one already up or waiting takes its place and starts its time again, so
//! the same player raising the same alert twice leaves one toast. A toast's
//! time stands still while the pointer rests on it or one of its actions
//! has the keyboard focus, so it never leaves from under the user.
//!
//! With motion on (`theme::moves`), a toast fades in when it is shown and
//! out at the end of its time, each over `theme::MOTION_FAST_S`. The stack
//! asks for a repaint every frame only while a fade runs; otherwise it asks
//! for one when the next toast is due to start leaving.
//!
//! [`Seen`] turns the snapshot's alerts into toasts: a
//! toast each time an alert appears that was not in the previous snapshot.
//! Staying present raises nothing more; going and coming back raises
//! again. Its rules are pure and tested here.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use eframe::egui;

use super::detail::Action;
use super::parts::{self, Tone};
use super::rows;
use super::shell;
use super::theme;
use crate::config::ToastSettings;
use crate::view::{Alert, BlockedBy, Phase, Snapshot};

/// How long a toast stays, seconds; one that offers an action stays longer.
pub const TOAST_S: f32 = 5.0;
pub const TOAST_WITH_ACTION_S: f32 = 9.0;
/// The most toasts shown at once; the next wait their turn, counted in a
/// quiet "+N more" line above the stack.
pub const SHOWN_MAX: usize = 2;
/// Below this window width (points) each toast is drawn compact, about one
/// row high (`parts::toast_card`).
pub const COMPACT_BELOW: f32 = 900.0;
/// The label of the action that only closes a toast.
const DISMISS: &str = "Dismiss";

/// A short notice, with what can be done about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub tone: Tone,
    /// Bold, above the text.
    pub title: Option<String>,
    pub text: String,
    /// Each action's label and what it asks for (`None`: only close).
    pub actions: Vec<(&'static str, Option<Action>)>,
    /// Stays until an action on it is pressed.
    pub sticky: bool,
    /// Tells the toast apart for replacing: a new toast with the same
    /// identity takes the place of the old one.
    pub identity: Option<String>,
}

impl Toast {
    /// A toast with text only.
    pub fn new(tone: Tone, text: impl Into<String>) -> Self {
        Toast {
            tone,
            title: None,
            text: text.into(),
            actions: Vec::new(),
            sticky: false,
            identity: None,
        }
    }

    pub fn titled(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Add an action; `None` only closes the toast.
    pub fn with(mut self, label: &'static str, action: Option<Action>) -> Self {
        self.actions.push((label, action));
        self
    }

    /// Make it stay until an action is pressed, adding "Dismiss" if it has
    /// none yet.
    pub fn sticky(mut self) -> Self {
        self.sticky = true;
        if !self.actions.iter().any(|(label, _)| *label == DISMISS) {
            self.actions.push((DISMISS, None));
        }
        self
    }

    pub fn identified(mut self, identity: impl Into<String>) -> Self {
        self.identity = Some(identity.into());
        self
    }

    /// How long it stays, seconds (`None`: until an action is pressed).
    pub fn life(&self) -> Option<f32> {
        if self.sticky {
            None
        } else if self.actions.is_empty() {
            Some(TOAST_S)
        } else {
            Some(TOAST_WITH_ACTION_S)
        }
    }
}

/// A toast on screen.
#[derive(Debug)]
struct Shown {
    toast: Toast,
    /// Its number, given when it comes up and kept when it is replaced:
    /// the id of its controls, so the focus on one of its actions survives
    /// an older toast leaving.
    serial: u64,
    /// When it came up (its fade-in), kept when it is replaced.
    born: Instant,
    /// When its time started: when it came up, or was last replaced; moved
    /// on by the time the user spends on it.
    since: Instant,
    /// When the user was last seen on it (pointer or keyboard focus), while
    /// they still are.
    held: Option<Instant>,
}

impl Shown {
    /// Seconds until its time is up (`None`: sticky).
    fn left(&self, now: Instant) -> Option<f32> {
        let age = now.saturating_duration_since(self.since).as_secs_f32();
        self.toast.life().map(|life| life - age)
    }
}

/// The toasts shown and waiting.
#[derive(Debug, Default)]
pub struct Stack {
    shown: Vec<Shown>,
    waiting: VecDeque<Toast>,
    /// The next toast's [`Shown::serial`].
    serial: u64,
}

impl Stack {
    /// Put a toast up, or in the queue when the stack is full. One with the
    /// identity of a toast already there replaces it, in its place, and
    /// starts its time again.
    pub fn push(&mut self, toast: Toast, now: Instant) {
        if let Some(identity) = &toast.identity {
            let same = |t: &Toast| t.identity.as_ref() == Some(identity);
            if let Some(s) = self.shown.iter_mut().find(|s| same(&s.toast)) {
                s.toast = toast;
                s.since = now;
                return;
            }
            if let Some(t) = self.waiting.iter_mut().find(|t| same(t)) {
                *t = toast;
                return;
            }
        }
        self.waiting.push_back(toast);
        self.fill(now);
    }

    /// Drop the toasts whose time is up and bring waiting ones up in
    /// their places.
    pub fn expire(&mut self, now: Instant) {
        self.shown.retain(|s| s.left(now).is_none_or(|l| l > 0.0));
        self.fill(now);
    }

    /// The toast shown at `i` had its action `k` pressed: it leaves (a
    /// waiting one comes up) and the action, if any, is returned.
    pub fn press(&mut self, i: usize, k: usize, now: Instant) -> Option<Action> {
        if i >= self.shown.len() {
            return None;
        }
        let gone = self.shown.remove(i);
        self.fill(now);
        gone.toast.actions.into_iter().nth(k).and_then(|(_, a)| a)
    }

    /// The toasts shown, oldest first.
    #[cfg(test)]
    pub fn shown(&self) -> impl Iterator<Item = &Toast> {
        self.shown.iter().map(|s| &s.toast)
    }

    /// How many toasts wait for a place.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Each shown toast's opacity now (1 throughout with motion off).
    fn opacities(&self, now: Instant, moves: bool) -> Vec<f32> {
        self.shown
            .iter()
            .map(|s| {
                if !moves {
                    return 1.0;
                }
                let age = now.saturating_duration_since(s.born).as_secs_f32();
                fade(age, s.left(now))
            })
            .collect()
    }

    /// When to draw again: `None` for no need, zero while a fade runs,
    /// else when the next toast starts to leave (its fade-out, with motion
    /// on).
    pub fn next_repaint(&self, now: Instant, moves: bool) -> Option<Duration> {
        let fade_s = if moves { theme::MOTION_FAST_S } else { 0.0 };
        let mut next: Option<f32> = None;
        for s in &self.shown {
            let age = now.saturating_duration_since(s.born).as_secs_f32();
            if age < fade_s {
                return Some(Duration::ZERO);
            }
            // A held toast's time stands still: moving off it is an input
            // event, which draws anyway.
            if s.held.is_some() {
                continue;
            }
            if let Some(left) = s.left(now) {
                let until = left - fade_s;
                if until <= 0.0 {
                    return Some(Duration::ZERO);
                }
                next = Some(next.map_or(until, |n| n.min(until)));
            }
        }
        next.map(Duration::from_secs_f32)
    }

    /// Draw the toasts at the bottom right, above the footer, drop those
    /// whose time is up, and put what a pressed action asks for in
    /// `actions`.
    pub fn show(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let now = Instant::now();
        self.carry_holds(now);
        self.expire(now);
        if self.shown.is_empty() {
            return;
        }
        let moves = theme::moves(ctx);
        let opacities = self.opacities(now, moves);
        let compact = ctx.content_rect().width() < COMPACT_BELOW;
        let more = more_line(self.waiting());
        let mut pressed = None;
        let mut held = vec![false; self.shown.len()];
        egui::Area::new(egui::Id::unique("toasts"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::RIGHT_BOTTOM,
                [-theme::GAP_M, -(shell::FOOTER_HEIGHT + theme::GAP_M)],
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP_S;
                // Room for the waiting count; drawn once the stack's right
                // edge is known, so it lines up with the cards.
                let more_row = more
                    .as_ref()
                    .map(|_| ui.allocate_space(egui::vec2(0.0, parts::MORE_H)).1);
                for (i, (s, opacity)) in self.shown.iter().zip(&opacities).enumerate() {
                    let t = &s.toast;
                    let labels: Vec<&str> = t.actions.iter().map(|(label, _)| *label).collect();
                    let title = t.title.as_deref();
                    // An id from the toast's own number, not its place.
                    let scope =
                        egui::UiBuilder::new().scope_id(ui.scope_id().with(("toast", s.serial)));
                    let out = ui
                        .scope_builder(scope, |ui| {
                            parts::toast_card(
                                ui, t.tone, title, &t.text, &labels, *opacity, compact,
                            )
                        })
                        .inner;
                    held[i] = out.held;
                    if let Some(k) = out.pressed {
                        pressed = Some((i, k));
                    }
                }
                if let (Some(more), Some(row)) = (&more, more_row) {
                    let right = ui.min_rect().right();
                    parts::toast_more(ui, more, right, row.top());
                }
            });
        self.hold(&held, now);
        if let Some((i, k)) = pressed {
            actions.extend(self.press(i, k, now));
        }
        match self.next_repaint(now, moves) {
            Some(Duration::ZERO) => ctx.request_repaint(),
            // A little late rather than early, so the frame finds it gone.
            Some(after) => ctx.request_repaint_after(after.max(Duration::from_millis(50))),
            None => {}
        }
    }

    /// Bring waiting toasts up while there is room.
    fn fill(&mut self, now: Instant) {
        while self.shown.len() < SHOWN_MAX {
            let Some(toast) = self.waiting.pop_front() else {
                break;
            };
            self.shown.push(Shown {
                toast,
                serial: self.serial,
                born: now,
                since: now,
                held: None,
            });
            self.serial += 1;
        }
    }

    /// Carry the time the user has been on a toast since the last frame:
    /// its time stands still meanwhile. Called before [`Self::expire`].
    fn carry_holds(&mut self, now: Instant) {
        for s in &mut self.shown {
            if let Some(last) = s.held {
                s.since += now.saturating_duration_since(last);
                s.held = Some(now);
            }
        }
    }

    /// Note which shown toasts the user is on now (`held[i]` for the toast
    /// at `i`). A held toast also gets back to full strength if its
    /// fade-out had begun, and stays so while held.
    fn hold(&mut self, held: &[bool], now: Instant) {
        for (s, on) in self.shown.iter_mut().zip(held) {
            if !*on {
                s.held = None;
                continue;
            }
            s.held = Some(now);
            if let Some(life) = s.toast.life() {
                let standing = Duration::from_secs_f32((life - theme::MOTION_FAST_S).max(0.0));
                if let Some(latest) = now.checked_sub(standing) {
                    s.since = s.since.max(latest);
                }
            }
        }
    }
}

/// The quiet line above the stack while `waiting` toasts wait for a place.
fn more_line(waiting: usize) -> Option<String> {
    (waiting > 0).then(|| format!("+{waiting} more"))
}

/// A toast's opacity `age` seconds after it came up with `left` seconds of
/// its time remaining (`None`: sticky, no fade-out).
fn fade(age: f32, left: Option<f32>) -> f32 {
    let fade_in = theme::ease(age / theme::MOTION_FAST_S);
    let fade_out = left.map_or(1.0, |l| theme::ease(l / theme::MOTION_FAST_S));
    fade_in.min(fade_out)
}

// ---------------------------------------------------------------------------
// The alerts' toasts
// ---------------------------------------------------------------------------

/// The `[window.toasts]` switch an alert's toast answers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Blocked,
    BlockedYou,
    #[cfg(feature = "game")]
    GameWarnings,
}

impl Class {
    fn on(self, switches: &ToastSettings) -> bool {
        match self {
            Class::Blocked => switches.blocked,
            Class::BlockedYou => switches.blocked_you,
            #[cfg(feature = "game")]
            Class::GameWarnings => switches.game_warnings,
        }
    }
}

/// The alerts of the previous snapshot that raise toasts, by identity.
#[derive(Debug, Default)]
pub struct Seen {
    last: HashSet<String>,
}

impl Seen {
    /// The toasts for the alerts in `snapshot` that were not in the
    /// previous one. An alert whose class is switched off raises nothing
    /// but still counts as seen, so switching the class on later does not
    /// bring it back. Without a running session the remembered alerts are
    /// forgotten.
    pub fn news(&mut self, snapshot: Option<&Snapshot>, switches: &ToastSettings) -> Vec<Toast> {
        let Some(s) = snapshot.filter(|s| s.phase == Phase::Running) else {
            self.last.clear();
            return Vec::new();
        };
        let mut now = HashSet::new();
        let mut out = Vec::new();
        for a in &s.alerts {
            let Some((class, identity)) = key(a) else {
                continue;
            };
            // `insert` is false for one already counted in this snapshot.
            if now.insert(identity.clone()) && !self.last.contains(&identity) && class.on(switches)
            {
                out.push(toast_of(s, a).identified(identity));
            }
        }
        self.last = now;
        out
    }
}

/// The identity of an alert that raises a toast (`None`: it raises none),
/// whatever its class's switch: what [`Seen::news`] tells apart.
pub fn identity(a: &Alert) -> Option<String> {
    key(a).map(|(_, identity)| identity)
}

/// The class and identity of an alert that raises a toast: its kind and
/// the player's Steam ID (the slot, for a blocked ID in a game slot). The
/// figures that change while it stands (seconds, attempts) are left out.
fn key(a: &Alert) -> Option<(Class, String)> {
    match a {
        // A block made while the player is connected raises none: whoever
        // made it knows, and the row says when it applies.
        Alert::Blocked { waiting: true, .. } => None,
        Alert::Blocked { who, .. } => Some((Class::Blocked, format!("blocked/{}", who.steam_id))),
        Alert::ProbablyBlockedYou { who, .. } => {
            Some((Class::BlockedYou, format!("blocked-you/{}", who.steam_id)))
        }
        #[cfg(feature = "game")]
        Alert::IdMismatch { who, .. } => {
            Some((Class::GameWarnings, format!("id-mismatch/{}", who.steam_id)))
        }
        #[cfg(feature = "game")]
        Alert::BlockedIdInGame { slot, .. } => {
            Some((Class::GameWarnings, format!("blocked-in-game/slot {slot}")))
        }
        #[cfg(feature = "game")]
        Alert::Invisible { who, .. } => {
            Some((Class::GameWarnings, format!("invisible/{}", who.steam_id)))
        }
        _ => None,
    }
}

/// The toast of an alert [`key`] knows (identity added by the caller).
fn toast_of(s: &Snapshot, a: &Alert) -> Toast {
    let details = |id: crate::model::SteamId| Some(Action::ShowPlayer(id.0));
    match a {
        Alert::Blocked { who, by, rules, .. } => {
            let name = rows::who_called(s, who);
            let mut text = format!("{name} {}.", blocked_why(by));
            if *rules > 0 {
                text.push_str(" Connection is being cut.");
            }
            Toast::new(Tone::Bad, text)
                .titled("Blocked player connected")
                .with("Details", details(who.steam_id))
        }
        Alert::ProbablyBlockedYou {
            who,
            attempts,
            blocked_back,
        } => {
            let name = rows::who_called(s, who);
            let ended = if *attempts == 1 {
                "1 session ended within seconds.".to_owned()
            } else {
                format!("{attempts} sessions in a row ended within seconds.")
            };
            let toast = Toast::new(Tone::Warn, ended.clone())
                .titled(format!("{name} has probably blocked you"));
            if *blocked_back {
                Toast {
                    text: format!("{ended} They are blocked for the rest of this run."),
                    ..toast
                }
                .with("Details", details(who.steam_id))
                .sticky()
            } else {
                toast
                    .with(
                        "Temporary block",
                        Some(Action::TempBlock(who.steam_id, name)),
                    )
                    .sticky()
            }
        }
        #[cfg(feature = "game")]
        Alert::IdMismatch { who, .. } => {
            let name = rows::who_called(s, who);
            Toast::new(
                Tone::Bad,
                format!("The game reports another Steam ID for {name} than Steam does."),
            )
            .titled("Steam ID does not match")
            .with("Details", details(who.steam_id))
        }
        #[cfg(feature = "game")]
        Alert::BlockedIdInGame { name, .. } => Toast::new(
            Tone::Bad,
            format!("{name} is on your block list and in your world without a connection."),
        )
        .titled("Blocked player in your world"),
        #[cfg(feature = "game")]
        Alert::Invisible { who, secs } => {
            let name = rows::who_called(s, who);
            Toast::new(
                Tone::Warn,
                format!(
                    "{name} has been connected for {secs} s but never appeared in your world, \
                     and almost no data arrives."
                ),
            )
            .titled("Invisible player")
            .with("Details", details(who.steam_id))
        }
        // `key` lets no other alert through.
        _ => Toast::new(Tone::Neutral, String::new()),
    }
}

/// Why a blocked player is blocked, as the end of a sentence that starts
/// with their name (the row's line, `rows::blocked_text`, says the same).
fn blocked_why(by: &BlockedBy) -> String {
    match by {
        BlockedBy::Steam => "is blocked on your Steam account".into(),
        BlockedBy::List { note } if note.is_empty() => "is on your block list".into(),
        BlockedBy::List { note } => format!("is on your block list (note: “{note}”)"),
        BlockedBy::Linked { lender: true, .. } => {
            "is linked to a player on your block list: both play copies from the same lender".into()
        }
        BlockedBy::Linked { .. } => "is linked to a player on your block list".into(),
        BlockedBy::Address => "uses a connection on your block list".into(),
        BlockedBy::BlockedMe { attempts } => format!(
            "is blocked for this run: they probably blocked you ({attempts} sessions ended at once)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SteamId;
    use crate::view::Who;

    fn who(id: u64, name: &str) -> Who {
        Who {
            steam_id: SteamId(id),
            name: Some(name.to_owned()),
        }
    }

    fn running(alerts: Vec<Alert>) -> Snapshot {
        Snapshot {
            phase: Phase::Running,
            alerts,
            ..Snapshot::default()
        }
    }

    fn blocked(id: u64, rules: usize) -> Alert {
        Alert::Blocked {
            who: who(id, "Pale Lantern"),
            by: BlockedBy::List {
                note: String::new(),
            },
            rules,
            waiting: false,
        }
    }

    fn blocked_you(id: u64, attempts: u32, blocked_back: bool) -> Alert {
        Alert::ProbablyBlockedYou {
            who: who(id, "Low Tide Sam"),
            attempts,
            blocked_back,
        }
    }

    fn all_on() -> ToastSettings {
        ToastSettings::default()
    }

    fn labels(t: &Toast) -> Vec<&str> {
        t.actions.iter().map(|(l, _)| *l).collect()
    }

    #[test]
    fn a_blocked_player_raises_a_titled_bad_toast_with_details() {
        let mut seen = Seen::default();
        let s = running(vec![blocked(7, 2)]);
        let news = seen.news(Some(&s), &all_on());
        assert_eq!(news.len(), 1);
        let t = &news[0];
        assert_eq!(t.tone, Tone::Bad);
        assert_eq!(t.title.as_deref(), Some("Blocked player connected"));
        assert_eq!(
            t.text,
            "Pale Lantern is on your block list. Connection is being cut."
        );
        assert_eq!(t.actions, vec![("Details", Some(Action::ShowPlayer(7)))]);
        assert!(!t.sticky);

        // No firewall rules: nothing is being cut.
        let mut seen = Seen::default();
        let news = seen.news(Some(&running(vec![blocked(7, 0)])), &all_on());
        assert_eq!(news[0].text, "Pale Lantern is on your block list.");
    }

    #[test]
    fn a_block_that_waits_for_the_sessions_end_raises_no_toast() {
        let waiting = Alert::Blocked {
            who: who(7, "Pale Lantern"),
            by: BlockedBy::Steam,
            rules: 0,
            waiting: true,
        };
        assert_eq!(identity(&waiting), None);
        let mut seen = Seen::default();
        assert!(
            seen.news(Some(&running(vec![waiting])), &all_on())
                .is_empty()
        );
    }

    #[test]
    fn probably_blocked_you_is_sticky_and_offers_a_temporary_block() {
        let mut seen = Seen::default();
        let news = seen.news(Some(&running(vec![blocked_you(9, 3, false)])), &all_on());
        let t = &news[0];
        assert_eq!(t.tone, Tone::Warn);
        assert_eq!(
            t.title.as_deref(),
            Some("Low Tide Sam has probably blocked you")
        );
        assert_eq!(t.text, "3 sessions in a row ended within seconds.");
        assert!(t.sticky);
        assert_eq!(t.life(), None);
        assert_eq!(
            t.actions,
            vec![
                (
                    "Temporary block",
                    Some(Action::TempBlock(SteamId(9), "Low Tide Sam".into()))
                ),
                ("Dismiss", None),
            ]
        );

        let mut seen = Seen::default();
        let news = seen.news(Some(&running(vec![blocked_you(9, 1, true)])), &all_on());
        let t = &news[0];
        assert_eq!(
            t.text,
            "1 session ended within seconds. They are blocked for the rest of this run."
        );
        assert_eq!(labels(t), vec!["Details", "Dismiss"]);
        assert!(t.sticky);
    }

    #[test]
    fn other_alerts_raise_nothing() {
        let mut seen = Seen::default();
        let s = running(vec![
            Alert::SharedRelay {
                who: who(7, "Ysolde"),
            },
            Alert::Unseen {
                who: who(7, "Ysolde"),
                secs: 4,
            },
            Alert::TcpNote,
        ]);
        assert!(seen.news(Some(&s), &all_on()).is_empty());
    }

    #[test]
    fn a_class_switched_off_raises_nothing_and_stays_seen() {
        let mut seen = Seen::default();
        let off = ToastSettings {
            blocked: false,
            ..ToastSettings::default()
        };
        let s = running(vec![blocked(7, 1), blocked_you(9, 2, false)]);
        let news = seen.news(Some(&s), &off);
        assert_eq!(news.len(), 1);
        assert!(news[0].sticky);
        // Switched on again: the standing alert is not replayed.
        assert!(seen.news(Some(&s), &all_on()).is_empty());
    }

    #[test]
    fn an_alert_raises_when_it_appears_not_while_it_stays() {
        let mut seen = Seen::default();
        let with = running(vec![blocked(7, 1)]);
        let without = running(Vec::new());
        assert_eq!(seen.news(Some(&with), &all_on()).len(), 1);
        assert!(seen.news(Some(&with), &all_on()).is_empty());
        assert!(seen.news(Some(&without), &all_on()).is_empty());
        assert_eq!(seen.news(Some(&with), &all_on()).len(), 1);
    }

    #[test]
    fn without_a_running_session_the_seen_alerts_are_forgotten() {
        let mut seen = Seen::default();
        let with = running(vec![blocked(7, 1)]);
        assert_eq!(seen.news(Some(&with), &all_on()).len(), 1);
        assert!(seen.news(None, &all_on()).is_empty());
        assert_eq!(seen.news(Some(&with), &all_on()).len(), 1);
        let waiting = Snapshot {
            phase: Phase::WaitingForGame,
            ..with.clone()
        };
        assert!(seen.news(Some(&waiting), &all_on()).is_empty());
        assert_eq!(seen.news(Some(&with), &all_on()).len(), 1);
    }

    #[test]
    fn the_identity_ignores_the_changing_figures() {
        let mut seen = Seen::default();
        assert_eq!(
            seen.news(Some(&running(vec![blocked_you(9, 2, false)])), &all_on())
                .len(),
            1
        );
        assert!(
            seen.news(Some(&running(vec![blocked_you(9, 3, false)])), &all_on())
                .is_empty()
        );
        // Another player raises their own.
        assert_eq!(
            seen.news(
                Some(&running(vec![
                    blocked_you(9, 3, false),
                    blocked_you(10, 2, false)
                ])),
                &all_on()
            )
            .len(),
            1
        );
    }

    #[cfg(feature = "game")]
    #[test]
    fn the_game_warnings_raise_toasts_by_their_own_switch() {
        let alerts = vec![
            Alert::IdMismatch {
                who: who(7, "Ysolde"),
                reported: None,
            },
            Alert::BlockedIdInGame {
                name: "Greywick".into(),
                slot: 2,
            },
            Alert::Invisible {
                who: who(8, "Pale Lantern"),
                secs: 12,
            },
        ];
        let mut seen = Seen::default();
        let news = seen.news(Some(&running(alerts.clone())), &all_on());
        let tones: Vec<Tone> = news.iter().map(|t| t.tone).collect();
        assert_eq!(tones, vec![Tone::Bad, Tone::Bad, Tone::Warn]);
        assert_eq!(labels(&news[0]), vec!["Details"]);
        assert!(news[1].actions.is_empty());
        assert_eq!(
            news[2].actions,
            vec![("Details", Some(Action::ShowPlayer(8)))]
        );

        // `secs` changing is the same alert.
        let mut later = alerts.clone();
        later[2] = Alert::Invisible {
            who: who(8, "Pale Lantern"),
            secs: 30,
        };
        assert!(seen.news(Some(&running(later)), &all_on()).is_empty());

        let off = ToastSettings {
            game_warnings: false,
            ..ToastSettings::default()
        };
        let mut seen = Seen::default();
        assert!(seen.news(Some(&running(alerts)), &off).is_empty());
    }

    fn plain(text: &str) -> Toast {
        Toast::new(Tone::Neutral, text)
    }

    fn texts(stack: &Stack) -> Vec<&str> {
        stack.shown().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn a_third_toast_waits_and_shows_when_one_leaves() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        for text in ["a", "b"] {
            stack.push(plain(text), t0);
        }
        let t1 = t0 + Duration::from_secs(2);
        stack.push(plain("c"), t1);
        assert_eq!(texts(&stack), vec!["a", "b"]);
        assert_eq!(stack.waiting(), 1);
        // The first two leave at 5 s; "c" comes up then, its time
        // starting there and not when it was pushed.
        let t5 = t0 + Duration::from_secs_f32(TOAST_S);
        stack.expire(t5);
        assert_eq!(texts(&stack), vec!["c"]);
        stack.expire(t5 + Duration::from_secs_f32(TOAST_S - 0.5));
        assert_eq!(texts(&stack), vec!["c"]);
        stack.expire(t5 + Duration::from_secs_f32(TOAST_S));
        assert!(texts(&stack).is_empty());
    }

    #[test]
    fn the_waiting_toasts_are_counted_above_the_stack() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        assert_eq!(more_line(stack.waiting()), None);
        for text in ["a", "b", "c", "d", "e"] {
            stack.push(plain(text), t0);
        }
        assert_eq!(texts(&stack).len(), SHOWN_MAX);
        assert_eq!(more_line(stack.waiting()).as_deref(), Some("+3 more"));
        // The count goes down as they come up.
        stack.press(0, 0, t0);
        assert_eq!(more_line(stack.waiting()).as_deref(), Some("+2 more"));
        stack.expire(t0 + Duration::from_secs_f32(TOAST_S));
        assert_eq!(texts(&stack), vec!["d", "e"]);
        assert_eq!(more_line(stack.waiting()), None);
    }

    #[test]
    fn pressing_an_action_closes_the_toast_and_brings_up_the_next() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a").with("Show", Some(Action::ShowConnection)), t0);
        stack.push(plain("b").sticky(), t0);
        stack.push(plain("c"), t0);
        stack.push(plain("d"), t0);
        assert_eq!(stack.press(0, 0, t0), Some(Action::ShowConnection));
        assert_eq!(texts(&stack), vec!["b", "c"]);
        // "Dismiss" only closes.
        assert_eq!(stack.press(0, 0, t0), None);
        assert_eq!(texts(&stack), vec!["c", "d"]);
    }

    #[test]
    fn a_sticky_toast_keeps_its_place_while_others_wait() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("s").sticky(), t0);
        for text in ["a", "b", "c"] {
            stack.push(plain(text), t0);
        }
        // The timed ones pass through the other place one after another.
        assert_eq!(texts(&stack), vec!["s", "a"]);
        stack.expire(t0 + Duration::from_secs_f32(TOAST_S));
        assert_eq!(texts(&stack), vec!["s", "b"]);
        assert_eq!(stack.waiting(), 1);
    }

    #[test]
    fn the_same_identity_replaces_and_restarts_the_time() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("old").identified("x"), t0);
        stack.push(plain("other"), t0);
        let t3 = t0 + Duration::from_secs(3);
        stack.push(plain("new").identified("x"), t3);
        assert_eq!(texts(&stack), vec!["new", "other"]);
        stack.expire(t0 + Duration::from_secs_f32(TOAST_S));
        assert_eq!(texts(&stack), vec!["new"]);
        stack.expire(t3 + Duration::from_secs_f32(TOAST_S));
        assert!(texts(&stack).is_empty());

        // A waiting one is replaced in the queue.
        let mut stack = Stack::default();
        for text in ["a", "b"] {
            stack.push(plain(text), t0);
        }
        stack.push(plain("old").identified("y"), t0);
        stack.push(plain("new").identified("y"), t0);
        assert_eq!(stack.waiting(), 1);
        stack.expire(t0 + Duration::from_secs_f32(TOAST_S));
        assert_eq!(texts(&stack), vec!["new"]);
    }

    #[test]
    fn a_sticky_toast_never_expires() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("s").sticky(), t0);
        stack.push(plain("p"), t0);
        stack.expire(t0 + Duration::from_secs(3600));
        assert_eq!(texts(&stack), vec!["s"]);
        assert_eq!(labels(stack.shown().next().unwrap()), vec!["Dismiss"]);
        // Nothing to come back for.
        assert_eq!(
            stack.next_repaint(t0 + Duration::from_secs(3600), true),
            None
        );
    }

    #[test]
    fn repaints_run_only_while_a_fade_does() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a"), t0);
        // Fading in.
        assert_eq!(stack.next_repaint(t0, true), Some(Duration::ZERO));
        // Standing: come back when the fade-out starts.
        let t1 = t0 + Duration::from_secs(1);
        let due = stack.next_repaint(t1, true).unwrap();
        let expected = TOAST_S - 1.0 - theme::MOTION_FAST_S;
        assert!((due.as_secs_f32() - expected).abs() < 0.01);
        // Motion off: no fade, come back when it is gone.
        assert_eq!(stack.next_repaint(t0, false), Some(Duration::from_secs(5)));
        assert_eq!(stack.opacities(t0, false), vec![1.0]);
        // Fading out at the end.
        let end = t0 + Duration::from_secs_f32(TOAST_S - theme::MOTION_FAST_S / 2.0);
        assert_eq!(stack.next_repaint(end, true), Some(Duration::ZERO));
        let o = stack.opacities(end, true)[0];
        assert!(o > 0.0 && o < 1.0);
    }

    #[test]
    fn a_held_toast_keeps_its_time() {
        let t0 = Instant::now();
        let at = |s: f32| t0 + Duration::from_secs_f32(s);
        let mut stack = Stack::default();
        stack.push(plain("a"), t0);
        stack.push(plain("b"), t0);
        // The user comes onto "a" at 2 s and stays until 20 s.
        stack.carry_holds(at(2.0));
        stack.expire(at(2.0));
        stack.hold(&[true, false], at(2.0));
        stack.carry_holds(at(20.0));
        stack.expire(at(20.0));
        assert_eq!(texts(&stack), vec!["a"]);
        stack.hold(&[false], at(20.0));
        // The 3 s it had left when held run from there.
        stack.expire(at(22.9));
        assert_eq!(texts(&stack), vec!["a"]);
        stack.expire(at(23.1));
        assert!(texts(&stack).is_empty());
    }

    #[test]
    fn a_toast_held_while_fading_out_comes_back() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a"), t0);
        let late = t0 + Duration::from_secs_f32(TOAST_S - theme::MOTION_FAST_S / 2.0);
        assert!(stack.opacities(late, true)[0] < 1.0);
        stack.hold(&[true], late);
        assert!(stack.opacities(late, true)[0] > 0.999);
    }

    #[test]
    fn a_held_toast_asks_for_no_timed_repaint() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a"), t0);
        // Held during its fade-out, and still held a while later.
        let late = t0 + Duration::from_secs_f32(TOAST_S - theme::MOTION_FAST_S / 2.0);
        stack.hold(&[true], late);
        assert_eq!(stack.next_repaint(late, true), None);
        let later = late + Duration::from_secs(30);
        stack.carry_holds(later);
        stack.hold(&[true], later);
        assert_eq!(stack.next_repaint(later, true), None);
        assert_eq!(stack.next_repaint(later, false), None);
        // Let go: its fade-out runs again.
        stack.hold(&[false], later);
        assert!(stack.next_repaint(later, true).is_some());
    }

    #[test]
    fn a_toast_keeps_its_number_when_others_leave_or_it_is_replaced() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a"), t0);
        stack.push(plain("b").identified("x"), t0);
        let serial = |stack: &Stack| stack.shown.iter().map(|s| s.serial).collect::<Vec<_>>();
        assert_eq!(serial(&stack), vec![0, 1]);
        stack.press(0, 0, t0);
        stack.push(plain("c").identified("x"), t0);
        stack.push(plain("d"), t0);
        assert_eq!(texts(&stack), vec!["c", "d"]);
        assert_eq!(serial(&stack), vec![1, 2]);
    }

    #[test]
    fn a_replaced_toast_does_not_fade_in_again() {
        let t0 = Instant::now();
        let mut stack = Stack::default();
        stack.push(plain("a").identified("x"), t0);
        let t2 = t0 + Duration::from_secs(2);
        stack.push(plain("b").identified("x"), t2);
        assert_eq!(stack.opacities(t2, true), vec![1.0]);
    }
}
