//! What each row of the Session page says, worked out from a snapshot.
//!
//! Nothing here draws: [`rows`] turns a [`Snapshot`] into one [`RowView`]
//! per player, holding the words, figures and marks of that row, and
//! `session.rs` paints them. The rules live here so they can be tested
//! without a window:
//!
//! - **Which name leads.** With a character from the game, the character's
//!   name leads and the Steam name stands beneath (or the other way round,
//!   by the `lead` setting). Without one the Steam name leads and the line
//!   beneath says what the session is doing ("Connecting…").
//! - **Lines and badges** (design brief, round 10). What needs action is a
//!   line on the player's row: blocked, ID mismatch, invisible, probably
//!   blocked you, one-sided path, no data arriving. What is only worth
//!   knowing is a badge under the place: VPN and other network kinds,
//!   shared connection, inflated ping, uncertain place, shared relay, shared
//!   copy, a note. Their explanations are tooltips.
//! - **Ping colour.** Neutral, warm from [`PING_WARM_MS`], red from
//!   [`PING_BAD_MS`]. "Unstable" is its own mark: jitter above
//!   [`JITTER_HIGH_MS`] or more than [`LOSS_HIGH_PCT`] % of checks
//!   unanswered.
//!
//! [`PingHistory`] keeps the last minute of each player's ping for the
//! graph mode.

use std::collections::{HashMap, VecDeque};

use super::icons::Icon;
use super::parts::{Path, Tone};
use super::shell::FootItem;
use super::theme;
use crate::config::LeadName;
use crate::geo::NetKind;
use crate::model::SteamId;
use crate::view::{
    Alert, BlockedBy, Loss, OneSided, OwnConnection, PeerRow, PlaceTag, ProbeView, RelayKind,
    SessionState, Snapshot, Who,
};
use eframe::egui::Color32;

/// Typical ping from which the figure turns warm, ms.
pub const PING_WARM_MS: f64 = 150.0;
/// Typical ping from which the figure turns red, ms: the roll-catch
/// limit. The fastest roll chain leaves 16 to 17 vulnerable frames at
/// 60 fps (267 to 283 ms) and a reacted attack has that gap minus the
/// round trip to land, so from here a player who keeps rolling can't be
/// caught. Held in a two-player test: catches up to 267 ms, none at 295.
pub const PING_BAD_MS: f64 = 283.0;
/// Jitter above which a connection counts as unstable, ms.
pub const JITTER_HIGH_MS: f64 = 20.0;
/// Share of unanswered checks above which a connection counts as unstable,
/// percent.
pub const LOSS_HIGH_PCT: f64 = 5.0;
/// Whether a jitter is high, by the figure as shown ("20 ms" is not).
pub fn jitter_high(ms: f64) -> bool {
    ms.round_ties_even() > JITTER_HIGH_MS
}

/// Whether a share of unanswered checks is high, by the figure as shown.
pub fn loss_high(pct: f64) -> bool {
    pct.round_ties_even() > LOSS_HIGH_PCT
}

/// Share of your own probes lost above which the footer stops saying
/// "steady", percent.
pub const OWN_LOSS_PCT: f64 = 5.0;

/// How long the graph looks back, seconds.
pub const HISTORY_S: f64 = 60.0;

// ---------------------------------------------------------------------------
// The row
// ---------------------------------------------------------------------------

/// Which side of the session a player is on: the colour of the row's edge
/// and the icon before the name.
// Only the game tells the side: a build without it never makes one.
#[cfg_attr(not(feature = "game"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Host,
    White,
    Sunlight,
    Invader,
    /// An invader who defends an area for a covenant (Aldrich Faithful,
    /// Watchdogs of Farron): the game shows them in a blue-violet.
    Guard,
    Mad,
    Blue,
    /// A team this window has no colour for (arena, friend...).
    Other,
}

impl Side {
    pub fn color(self) -> Color32 {
        match self {
            Side::Host => theme::EMBER,
            Side::White => theme::SIDE_WHITE,
            Side::Sunlight => theme::SIDE_GOLD,
            Side::Invader => theme::SIDE_RED,
            Side::Guard => theme::SIDE_INDIGO,
            Side::Mad => theme::SIDE_PURPLE,
            Side::Blue => theme::SIDE_BLUE,
            Side::Other => theme::MUTED,
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Side::Host => Icon::Crown,
            // A sunlight phantom is the same ghost in gold: its colour and
            // its label tell it from a white one.
            Side::White | Side::Sunlight | Side::Other => Icon::Phantom,
            Side::Invader | Side::Guard => Icon::Invader,
            Side::Mad => Icon::Mad,
            Side::Blue => Icon::Shield,
        }
    }
}

/// The game's view of a player, as the row shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Character {
    pub side: Side,
    /// The side in words ("White phantom"): the icon's tooltip.
    pub side_label: String,
    pub level: u32,
    /// Why the attributes can't be real (the stat check), when they can't:
    /// the level is then drawn as a warning, with this as its tooltip.
    pub level_wrong: Option<String>,
    /// The covenant's name, when the player is in one.
    pub covenant: Option<String>,
    /// The number of the game's picture of the covenant, when it has one.
    pub covenant_picture: Option<u16>,
}

/// A small label under the place, with its explanation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Badge {
    pub text: String,
    pub tone: Tone,
    pub tip: String,
    /// What a click on it opens, when it opens something.
    pub opens: Option<Opens>,
}

/// The tab of the Details panel a badge (or the level) opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
// Only a build with the game reader makes a badge that opens Character.
#[cfg_attr(not(feature = "game"), allow(dead_code))]
pub enum Opens {
    /// Where the linked accounts are (the "shared copy" badge: the lending
    /// account).
    History,
    /// Where the stat check's findings are.
    Character,
}

/// One plain line on a player's own row: something that needs action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Red rather than warm.
    pub bad: bool,
    pub text: String,
}

/// How strongly the ping figure is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PingTone {
    Neutral,
    Warm,
    Bad,
}

/// The path tag: its kind, its words and its tooltip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathView {
    pub path: Path,
    pub text: String,
    pub tip: String,
}

/// Everything one row shows.
#[derive(Clone, Debug, PartialEq)]
pub struct RowView {
    /// Tells the rows apart (the Steam ID, or a number made from the game
    /// slot for a player without one).
    pub key: u64,
    /// The Steam ID, for the ping history (`None`: a game-only row).
    pub steam_id: Option<SteamId>,
    /// The name in front, and the line beneath it (the other name, or what
    /// the session is doing).
    pub lead: String,
    pub second: Option<String>,
    /// Letters for the avatar square, from the Steam name.
    pub initials: String,
    pub character: Option<Character>,
    /// The place and its tooltip; `place_muted`: it is a remark ("Place
    /// not known"), not a place.
    pub place: String,
    pub place_tip: Option<String>,
    pub place_muted: bool,
    pub badges: Vec<Badge>,
    /// Typical ping, ms.
    pub ping: Option<f64>,
    pub ping_tone: PingTone,
    pub unstable: bool,
    pub jitter_ms: Option<f64>,
    /// Checks without a reply, percent; `resent`: on the TCP fallback it is
    /// the share of data sent again instead.
    pub loss_pct: Option<f64>,
    pub loss_resent: bool,
    pub path: Option<PathView>,
    pub lines: Vec<Line>,
    /// Not (yet) a full participant: drawn in muted text.
    pub quiet: bool,
    /// The Steam name (the ID until Steam gives one; the character's name
    /// for a player without a session) and the character's name, for
    /// messages about the player.
    pub steam_name: String,
    pub character_name: Option<String>,
    /// Meetings before this session, and when the last one was (Unix ns).
    pub met: Option<(i64, i128)>,
    /// Earlier sessions in which the player's game reported another ID, and
    /// the last one (`game` feature; from the player history).
    pub id_altered: Option<(i64, i128)>,
    /// The character in full, for the expanded row and the Details panel.
    /// Made only for the rows that show it.
    pub sheet: Option<Sheet>,
}

impl RowView {
    /// The player as a message names them: "Ysolde (Pale Lantern)".
    pub fn called(&self) -> String {
        called(&self.steam_name, self.character_name.as_deref())
    }
}

/// A player as a message names them: the character with the Steam name in
/// brackets, or the Steam name alone when the game gave no character (or
/// one of the same name).
fn called(steam: &str, character: Option<&str>) -> String {
    match character {
        Some(c) if c != steam => format!("{c} ({steam})"),
        _ => steam.to_owned(),
    }
}

/// The player an alert names, as a message names them: the character from
/// the player's session row when the game gave one, then the Steam name
/// (from the row or the alert), then the Steam ID. The same whichever name
/// leads in the rows.
pub fn who_called(s: &Snapshot, who: &Who) -> String {
    let peer = s.peers.iter().find(|p| p.steam_id == who.steam_id);
    let steam = who
        .name
        .clone()
        .or_else(|| peer.and_then(|p| p.name.clone()))
        .unwrap_or_else(|| who.steam_id.to_string());
    #[allow(unused_mut)]
    let mut character: Option<&str> = None;
    #[cfg(feature = "game")]
    if let Some(player) = peer.and_then(|p| game_side::player(&p.character)) {
        character = Some(&player.data.name);
    }
    called(&steam, character)
}

/// One equipped item: its name, its upgrade ("+10", or empty) and the slot
/// it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub plus: String,
    pub slot: &'static str,
    /// Our own outline for this kind of item: drawn until, or instead of,
    /// the game's picture.
    pub glyph: Icon,
    /// The number of the game's picture of the item, when it has one.
    pub picture: Option<u16>,
}

/// The equipment slots as the game's equipment menu lays them out: the
/// three right-hand weapons, the three left-hand weapons, the four armour
/// pieces, the four rings. An [`Item`]'s `slot` is one of these names, so
/// its place on the grid follows from it ([`Item::place`]).
pub const SLOTS: [&[&str]; 4] = [
    &["Right hand 1", "Right hand 2", "Right hand 3"],
    &["Left hand 1", "Left hand 2", "Left hand 3"],
    &["Head", "Chest", "Arms", "Legs"],
    &["Ring 1", "Ring 2", "Ring 3", "Ring 4"],
];

impl Item {
    /// The item's line and column in [`SLOTS`], when its slot is one of
    /// them.
    pub fn place(&self) -> Option<(usize, usize)> {
        SLOTS.iter().enumerate().find_map(|(line, names)| {
            names
                .iter()
                .position(|n| *n == self.slot)
                .map(|col| (line, col))
        })
    }
}

/// A character in full, as the game holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sheet {
    /// What is equipped, in the order of [`SLOTS`]. Empty slots are left
    /// out; each item's slot name keeps its place.
    pub items: Vec<Item>,
    pub hp: u32,
    pub max_hp: u32,
    pub level: u32,
    /// The highest weapon upgrade the character has had (the game matches
    /// players by it).
    pub weapon_level: u8,
    pub focus: u32,
    pub stamina: u32,
    /// The nine attributes in the game's menu order, by their short names.
    pub attributes: [(&'static str, u32); 9],
    pub side: String,
    pub covenant: Option<String>,
    /// The game's slot for the player, 1 to 5.
    pub slot: u64,
    /// Who lends the player their copy of the game, when it is shared.
    pub lender: Option<String>,
    /// The stat check: the level the attributes add up to, when it is not
    /// the level shown, and what was found, one sentence each (`true`: it
    /// can't be real; `false`: a remark).
    pub real_level: Option<u32>,
    pub checks: Vec<(bool, String)>,
}

/// The figure's colour for a typical ping.
pub fn ping_tone(ms: f64) -> PingTone {
    // By the figure as shown, so "283" is never drawn in the warm colour.
    let ms = ms.round();
    if ms >= PING_BAD_MS {
        PingTone::Bad
    } else if ms >= PING_WARM_MS {
        PingTone::Warm
    } else {
        PingTone::Neutral
    }
}

/// Up to two letters for the avatar square, from the name as stored (in
/// the order of the text, not as drawn); "?" for a blank one.
fn initials(name: &str) -> String {
    if super::people::is_blank_name(name) {
        return "?".into();
    }
    let s: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if s.is_empty() { "?".into() } else { s }
}

/// The Valve site code in the monitor's relay label ("fra Frankfurt").
fn relay_code(label: &str) -> Option<&str> {
    let code = label.split_whitespace().next()?;
    (code != "?").then_some(code)
}

fn path_view(p: &PeerRow) -> PathView {
    match p.relay {
        RelayKind::Direct => PathView {
            path: Path::Direct,
            text: "direct".into(),
            tip: "Straight between your PC and theirs".into(),
        },
        RelayKind::Relayed | RelayKind::FlagOnly => {
            let label = p.relay_place.as_deref();
            let text = match label.and_then(relay_code) {
                Some(code) => format!("relay · {code}"),
                None => "relay".into(),
            };
            let tip = match label {
                Some(l) if relay_code(l).is_some() => format!("Through a Steam relay: {l}"),
                _ => "Through a Steam relay".into(),
            };
            PathView {
                path: Path::Relayed,
                text,
                tip,
            }
        }
        RelayKind::Tcp => PathView {
            path: Path::Plain,
            text: "tcp".into(),
            tip: "Steam moved this connection to its TCP fallback (direct, not a relay). \
                  The figures are measured from it."
                .into(),
        },
    }
}

fn network_word(kind: NetKind) -> &'static str {
    match kind {
        NetKind::Vpn => "VPN",
        NetKind::Datacenter => "datacenter or VPN",
        NetKind::Satellite => "satellite",
    }
}

/// The largest key of a row that stands for a player only the game lists:
/// its slot (1 to 5), far below any Steam ID.
pub const SLOT_KEY_MAX: u64 = 5;

/// The label of a player's place in the Details panel.
const PLACE_FACT: &str = "Location";

/// Said of a block made while the player is connected (`Alert::Blocked`
/// with `waiting`).
const BLOCK_WAITS: &str =
    "Blocked while connected: the block applies once this session with them has ended";

fn blocked_text(by: &BlockedBy) -> String {
    match by {
        BlockedBy::Steam => "You blocked this player on Steam".into(),
        BlockedBy::List { note } if note.is_empty() => "This player is on your block list".into(),
        BlockedBy::List { note } => {
            format!("This player is on your block list (note: “{note}”)")
        }
        BlockedBy::Linked { lender: true, .. } => {
            "Linked to a player on your block list: both play copies from the same lender".into()
        }
        BlockedBy::Linked { .. } => "Linked to a player on your block list".into(),
        BlockedBy::Address => "Uses a connection on your block list".into(),
        BlockedBy::BlockedMe { attempts } => format!(
            "Blocked for this run: they probably blocked you ({attempts} sessions ended at once)"
        ),
    }
}

/// The badges and lines the alerts add to the row of player `id`, and
/// whether the place can't be trusted (with what the ping still allows).
struct FromAlerts {
    badges: Vec<Badge>,
    lines: Vec<Line>,
    untrusted: Option<Option<f64>>,
    places: Option<String>,
    shared_exit: Option<usize>,
    inflated: Option<String>,
    met: Option<(i64, i128)>,
    id_altered: Option<(i64, i128)>,
    /// The badge of the user's note: history, not the connection.
    note_badge: Option<Badge>,
    one_sided: Option<OneSided>,
}

/// The row's line for a player whose game reports another Steam ID, with
/// that ID when it reads.
#[cfg(feature = "game")]
pub fn mismatch_line(reported: Option<SteamId>) -> String {
    let base = "The game reports another Steam ID for this player than Steam does";
    match reported {
        Some(r) => format!("{base}: {r}"),
        None => base.to_owned(),
    }
}

fn from_alerts(id: SteamId, alerts: &[Alert]) -> FromAlerts {
    let mut out = FromAlerts {
        badges: Vec::new(),
        lines: Vec::new(),
        untrusted: None,
        places: None,
        shared_exit: None,
        inflated: None,
        met: None,
        id_altered: None,
        note_badge: None,
        one_sided: None,
    };
    let warn = |text: String| Line { bad: false, text };
    let bad = |text: String| Line { bad: true, text };
    for a in alerts {
        match a {
            Alert::Unseen { who, secs } if who.steam_id == id => out
                .lines
                .push(warn(format!("No data arriving for {secs} s"))),
            Alert::SharedRelay { who } if who.steam_id == id => out.badges.push(Badge {
                text: "shared relay".into(),
                tone: Tone::Neutral,
                tip: "Uses the same Steam relay as another player in this session".into(),
                opens: None,
            }),
            Alert::Blocked {
                who, by, waiting, ..
            } if who.steam_id == id => {
                out.lines.push(bad(blocked_text(by)));
                if *waiting {
                    out.lines.push(warn(BLOCK_WAITS.into()));
                }
            }
            Alert::MetBefore { who, prior } if who.steam_id == id => {
                #[cfg(feature = "game")]
                {
                    out.id_altered = prior.id_altered;
                }
                let note = prior.note.as_deref().filter(|n| !n.is_empty());
                if prior.times_met > 0 {
                    out.met = Some((prior.times_met, prior.last_seen_ns));
                }
                // How often the player was met is said in the expanded
                // row, not by a chip; a note keeps its
                // chip.
                if let Some(n) = note {
                    out.note_badge = Some(Badge {
                        text: "note".into(),
                        tone: Tone::Neutral,
                        tip: format!("Your note: “{n}”"),
                        opens: None,
                    });
                }
            }
            Alert::OneSided { who, path, .. } if who.steam_id == id => {
                out.one_sided = Some(*path);
                out.lines.push(warn(
                    match path {
                        OneSided::TheirsDirect => {
                            "One-sided connection: their packets reach you directly, yours go through a relay"
                        }
                        OneSided::YoursDirect => {
                            "One-sided connection: your packets reach them directly, theirs come through a relay"
                        }
                    }
                    .into(),
                ));
            }
            Alert::PlaceUntrusted { who, cap_km, .. } if who.steam_id == id => {
                out.untrusted = Some(*cap_km);
            }
            Alert::PlacesDisagree {
                who,
                first,
                second,
                filled,
            } if who.steam_id == id => {
                out.places = Some(if *filled {
                    format!(
                        "{} knows only the country ({}). The place shown is {}'s: {}.",
                        first.0, first.1, second.0, second.1
                    )
                } else {
                    format!(
                        "The two location databases disagree. {}: {}. {}: {}. \
                         The place shown is {}'s.",
                        first.0, first.1, second.0, second.1, first.0
                    )
                });
            }
            Alert::SharedExit { who, players } if who.steam_id == id => {
                out.shared_exit = Some(*players);
            }
            Alert::InflatedPing { who, detail } if who.steam_id == id => {
                out.inflated = detail.map(|d| {
                    format!(
                        "The lowest ping is {:.0} ms; {:.0} km away allows about {:.0} ms. \
                         The connection takes a long way round, or the place is wrong.",
                        d.min_ms, d.km, d.bound_ms
                    )
                });
            }
            Alert::ProbablyBlockedYou { who, attempts, .. } if who.steam_id == id => {
                out.lines.push(warn(format!(
                    "This player has probably blocked you: {attempts} sessions in a row ended at once"
                )));
            }
            #[cfg(feature = "game")]
            Alert::IdMismatch { who, reported } if who.steam_id == id => {
                out.lines.push(bad(mismatch_line(*reported)));
            }
            #[cfg(feature = "game")]
            Alert::Invisible { who, secs } if who.steam_id == id => out.lines.push(warn(format!(
                "Connected for {secs} s but never appeared in your world, and almost no data arrives"
            ))),
            _ => {}
        }
    }
    out
}

/// The badges the place tags give, each with what the alerts know about it.
fn tag_badges(p: &PeerRow, a: &FromAlerts) -> Vec<Badge> {
    let cap = |km: Option<f64>| {
        km.map_or(String::new(), |km| {
            format!(" The ping puts them within {}\u{a0}km of you.", spaced(km))
        })
    };
    p.tags
        .iter()
        .map(|tag| match tag {
            PlaceTag::Network(kind) => Badge {
                text: network_word(*kind).into(),
                tone: Tone::Warn,
                tip: format!(
                    "This player is on a {} network, so the place is the network's, \
                     not the player's.{}",
                    network_word(*kind),
                    cap(a.untrusted.flatten())
                ),
                opens: None,
            },
            PlaceTag::SharedExit => Badge {
                text: "shared connection".into(),
                tone: Tone::Neutral,
                tip: match a.shared_exit {
                    Some(n) => format!("{n} different players have used this connection"),
                    None => "Several players have used this connection".into(),
                },
                opens: None,
            },
            PlaceTag::Inflated => Badge {
                text: "inflated ping".into(),
                tone: Tone::Neutral,
                tip: a
                    .inflated
                    .clone()
                    .unwrap_or_else(|| "The ping is far above what the distance needs".into()),
                opens: None,
            },
            PlaceTag::Uncertain => Badge {
                text: "place uncertain".into(),
                tone: Tone::Neutral,
                tip: a
                    .places
                    .clone()
                    .unwrap_or_else(|| "The two location databases disagree".into()),
                opens: None,
            },
        })
        .collect()
}

#[cfg(feature = "game")]
mod game_side {
    use super::{Badge, Character, Icon, Item, Opens, SLOTS, Sheet, Side, Tone};
    use crate::game::{self, SessionPlayer};
    use crate::gui::gameicons;
    use crate::itemnames::{ID_MASK, Kind};
    use crate::statcheck::{self, Report};
    use crate::view::CharState;

    /// The player's slot, when the game has one for the session.
    pub fn player(c: &CharState) -> Option<&SessionPlayer> {
        match c {
            CharState::InWorld(p) | CharState::Altered(p) | CharState::Paired(p) => Some(p),
            CharState::NotRead | CharState::Unmatched { .. } => None,
        }
    }

    /// The side and its words, from the game's team type, with what the
    /// team alone doesn't tell: a Warrior of Sunlight's phantom is gold, and
    /// a phantom called to defend a Way of Blue host is blue. The call is
    /// in the invasion type: 7 for a Blade of the Darkmoon and 21 for a Blue
    /// Sentinel in the run files (6 by its name, never seen). A member of
    /// either covenant who came by a white sign (type 1) is a white phantom.
    pub fn side(p: &SessionPlayer) -> (Side, String) {
        let cov = p.data.covenant;
        let defender = matches!(p.data.invade_type, 6 | 7 | 21);
        match p.team_type {
            1 => (Side::Host, "Host".into()),
            // A host without the ember's power is still the host.
            4 => (Side::Host, "Host, hollow".into()),
            2 if defender => (Side::Blue, "Blue phantom".into()),
            2 if cov == 2 => (Side::Sunlight, "Sunlight phantom".into()),
            2 => (Side::White, "White phantom".into()),
            3 => (Side::Invader, "Black phantom".into()),
            16 => (Side::Invader, "Dark spirit".into()),
            17 => (Side::Guard, "Watchdog of Farron".into()),
            18 => (Side::Guard, "Aldrich Faithful".into()),
            24 => (Side::Invader, "Darkwraith".into()),
            31 => (Side::Mad, "Mad phantom".into()),
            32 => (Side::Mad, "Mad spirit".into()),
            other => {
                let name = game::team_name(other);
                let mut chars = name.chars();
                let label = match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => name,
                };
                (Side::Other, label)
            }
        }
    }

    /// The stat check of the player's character (`statcheck`).
    pub fn report(p: &SessionPlayer) -> Report {
        statcheck::check(&statcheck::Input::of(p))
    }

    /// The badges the stat check gives a row: "invalid stats" for
    /// attributes that can't be real, then one per remark on HP, FP or
    /// stamina.
    pub fn stat_badges(r: &Report) -> Vec<Badge> {
        let mut out = Vec::new();
        if !r.invalid.is_empty() {
            out.push(Badge {
                text: "invalid stats".into(),
                tone: Tone::Warn,
                tip: r.invalid.join(" "),
                opens: Some(Opens::Character),
            });
        }
        for n in &r.notes {
            out.push(Badge {
                text: n.kind.label().into(),
                tone: if n.sure { Tone::Warn } else { Tone::Neutral },
                tip: n.text.clone(),
                opens: Some(Opens::Character),
            });
        }
        out
    }

    /// A weapon's name and its upgrade apart ("Longsword", "+5").
    fn split_plus(name: String) -> (String, String) {
        match name.rsplit_once('+') {
            Some((base, level))
                if !level.is_empty() && level.chars().all(|c| c.is_ascii_digit()) =>
            {
                (base.to_owned(), format!("+{level}"))
            }
            _ => (name, String::new()),
        }
    }

    /// Shields have their own outline; every other weapon is a sword.
    fn weapon_glyph(id: u32) -> Icon {
        match (id & ID_MASK) / 1_000_000 {
            20..=22 => Icon::Shield,
            _ => Icon::Sword,
        }
    }

    pub fn sheet(p: &SessionPlayer, found: &Report) -> Sheet {
        use crate::itemnames;
        let d = &p.data;
        let e = &d.equipment;
        // The game's gender byte: 0 is a female character. A few armour
        // pieces have a second picture for one.
        let female = d.gender == 0;
        let mut items = Vec::new();
        let hands = [(&e.right_hand, SLOTS[0]), (&e.left_hand, SLOTS[1])];
        for (ids, slots) in hands {
            for (id, slot) in ids.iter().zip(slots.iter().copied()) {
                if let Some(name) = itemnames::weapon(*id) {
                    let (name, plus) = split_plus(name);
                    items.push(Item {
                        name,
                        plus,
                        slot,
                        glyph: weapon_glyph(*id),
                        picture: gameicons::number(Kind::Weapon, *id, false),
                    });
                }
            }
        }
        let armour = [
            (e.head, Icon::Helm),
            (e.chest, Icon::Chest),
            (e.arms, Icon::Gauntlet),
            (e.legs, Icon::Leggings),
        ];
        for ((id, glyph), slot) in armour.into_iter().zip(SLOTS[2].iter().copied()) {
            if let Some(name) = itemnames::armor(id) {
                items.push(Item {
                    name: name.to_owned(),
                    plus: String::new(),
                    slot,
                    glyph,
                    picture: gameicons::number(Kind::Armor, id, female),
                });
            }
        }
        for (id, slot) in e.rings.into_iter().zip(SLOTS[3].iter().copied()) {
            if let Some(name) = itemnames::ring(id) {
                let (name, plus) = split_plus(name.to_owned());
                items.push(Item {
                    name,
                    plus,
                    slot,
                    glyph: Icon::Ring,
                    picture: gameicons::number(Kind::Ring, id, false),
                });
            }
        }
        let a = &d.attributes;
        let checks = (found.invalid.iter().map(|t| (true, t.clone())))
            .chain(found.notes.iter().map(|n| (false, n.text.clone())))
            .collect();
        Sheet {
            real_level: found.real_level,
            checks,
            items,
            hp: d.hp,
            max_hp: d.max_hp,
            level: d.soul_level,
            weapon_level: d.reinforce_lv,
            focus: d.max_fp,
            stamina: d.max_stamina,
            attributes: [
                ("VIG", a.vigor),
                ("ATN", a.attunement),
                ("END", a.endurance),
                ("VIT", a.vitality),
                ("STR", a.strength),
                ("DEX", a.dexterity),
                ("INT", a.intelligence),
                ("FTH", a.faith),
                ("LCK", a.luck),
            ],
            side: side(p).1,
            covenant: (d.covenant != 0).then(|| game::covenant_name(d.covenant)),
            slot: p.slot,
            lender: None,
        }
    }

    pub fn character(p: &SessionPlayer, found: &Report) -> Character {
        let (side, side_label) = side(p);
        Character {
            side,
            side_label,
            level: p.data.soul_level,
            level_wrong: (!found.invalid.is_empty()).then(|| found.invalid.join(" ")),
            covenant: (p.data.covenant != 0).then(|| game::covenant_name(p.data.covenant)),
            covenant_picture: gameicons::covenant_number(p.data.covenant),
        }
    }
}

/// The row of a live Steam session, and the stat check's first reason
/// when it found the character's attributes invalid.
fn peer_row(
    p: &PeerRow,
    alerts: &[Alert],
    lead: LeadName,
    full: bool,
) -> (RowView, Option<String>) {
    let a = from_alerts(p.steam_id, alerts);
    // Names as they can be drawn: a blank one says so, and nothing in a
    // name breaks the row (`people::shown_name`).
    let steam = p.name.as_deref().map_or_else(
        || p.steam_id.to_string(),
        |n| super::people::shown_name(n).into_owned(),
    );
    let mut badges = tag_badges(p, &a);
    badges.extend(a.badges.iter().cloned());
    badges.extend(a.note_badge.clone());

    let state_word = match p.state {
        SessionState::Connecting => Some("Connecting…".to_owned()),
        SessionState::Ended => Some("Session ended".to_owned()),
        SessionState::Active | SessionState::Unseen => None,
    };
    #[allow(unused_mut)]
    let (mut lead_name, mut second, mut character) = (steam.clone(), state_word.clone(), None);
    #[allow(unused_mut)]
    let (mut character_name, mut sheet): (Option<String>, Option<Sheet>) = (None, None);
    // The stat check's first reason, when it found the attributes invalid.
    #[allow(unused_mut)]
    let mut invalid: Option<String> = None;
    #[cfg(feature = "game")]
    {
        use crate::view::CharState;
        if let Some(player) = game_side::player(&p.character) {
            let found = game_side::report(player);
            character = Some(game_side::character(player, &found));
            sheet = full.then(|| game_side::sheet(player, &found));
            badges.extend(game_side::stat_badges(&found));
            invalid = found.invalid.into_iter().next();
            let name = super::people::shown_name(&player.data.name).into_owned();
            character_name = Some(name.clone());
            (lead_name, second) = match lead {
                LeadName::Character => (name, Some(steam.clone())),
                LeadName::Steam => (steam.clone(), Some(name)),
            };
        } else if state_word.is_none() {
            second = match p.character {
                CharState::Unmatched { was_in_world: true } => Some("Left your world".into()),
                CharState::Unmatched {
                    was_in_world: false,
                } => Some("Not in your world yet".into()),
                _ => None,
            };
        }
    }
    let _ = (lead, full);
    // A lent copy (shared copies, every build).
    if let crate::view::OwnerState::SharedBy { lender, remembered } = &p.owner {
        let from = lender.name.as_deref().map_or_else(
            || lender.steam_id.to_string(),
            |n| crate::gui::people::shown_name(n).into_owned(),
        );
        if let Some(sheet) = &mut sheet {
            sheet.lender = Some(from.clone());
        }
        badges.push(Badge {
            text: "shared copy".into(),
            tone: Tone::Neutral,
            tip: if *remembered {
                format!(
                    "Plays a Family Sharing copy lent by {from} (seen in an earlier run). \
                     Click for the lending account."
                )
            } else {
                format!(
                    "Plays a Family Sharing copy lent by {from}. Click for the lending account."
                )
            },
            opens: Some(Opens::History),
        });
    }

    let untrusted = a.untrusted.is_some() || p.place_ruled_out;
    let relayed = matches!(p.relay, RelayKind::Relayed | RelayKind::FlagOnly);
    // A network's own place (a datacenter, a VPN's exit) is shown as it
    // is: the badge under it says whose place it is.
    let network = p.tags.iter().find_map(|t| match t {
        PlaceTag::Network(kind) => Some(*kind),
        _ => None,
    });
    let shown_place = p.place_name.as_ref().or(p.place.as_ref());
    let (place, place_tip, place_muted) = match (shown_place, untrusted) {
        (Some(place), _) if network.is_some() => (
            place.clone(),
            network.map(|kind| {
                format!(
                    "{place}: where the {} network is, not where the player is",
                    network_word(kind)
                )
            }),
            false,
        ),
        (Some(place), true) => (
            "Place not trusted".to_owned(),
            Some(format!(
                "The location database says {place}, but that can't be where the player is"
            )),
            false,
        ),
        (Some(place), false) => (place.clone(), Some(place.clone()), false),
        (None, _) if relayed && p.state == SessionState::Active => (
            "Place not known".to_owned(),
            Some("Not known yet for this relayed connection".to_owned()),
            true,
        ),
        (None, _) => (String::new(), None, true),
    };

    let ping = p.rtt.map(|s| s.median);
    let (loss_pct, loss_resent) = match p.loss {
        Loss::NoReply(x) => (x, false),
        Loss::TcpResend(x) => (x, true),
    };
    let unstable = p.jitter_ms.is_some_and(jitter_high) || loss_pct.is_some_and(loss_high);
    let row = RowView {
        key: p.steam_id.0,
        steam_id: Some(p.steam_id),
        lead: lead_name,
        second,
        initials: p
            .name
            .as_deref()
            .map_or_else(|| initials(&p.steam_id.to_string()), initials),
        character,
        place,
        place_tip,
        place_muted,
        badges,
        ping,
        ping_tone: ping.map_or(PingTone::Neutral, ping_tone),
        unstable,
        jitter_ms: p.jitter_ms,
        loss_pct,
        loss_resent,
        path: Some(path_view(p)),
        lines: a.lines,
        quiet: !matches!(p.state, SessionState::Active | SessionState::Unseen),
        steam_name: steam,
        character_name,
        met: a.met,
        id_altered: a.id_altered,
        sheet,
    };
    (row, invalid)
}

/// A row with a name, a state and nothing measured.
#[cfg_attr(not(feature = "game"), allow(dead_code))]
fn bare_row(key: u64, lead: String, raw: &str, second: &str) -> RowView {
    RowView {
        key,
        steam_id: None,
        initials: initials(raw),
        steam_name: lead.clone(),
        character_name: None,
        met: None,
        id_altered: None,
        sheet: None,
        lead,
        second: Some(second.to_owned()),
        character: None,
        place: String::new(),
        place_tip: None,
        place_muted: true,
        badges: Vec::new(),
        ping: None,
        ping_tone: PingTone::Neutral,
        unstable: false,
        jitter_ms: None,
        loss_pct: None,
        loss_resent: false,
        path: None,
        lines: Vec::new(),
        quiet: true,
    }
}

/// A player who is not in the session, as the Details panel needs them
/// when it is opened from the Players or Blocks page: names and earlier
/// meetings, no connection and no character. Like every row's, its names
/// are as they are drawn (`people::shown_name`): whoever draws a row's
/// name draws it as it is, since a second pass would turn a right-to-left
/// name round again.
pub fn known_row(
    id: SteamId,
    steam_name: String,
    character: Option<String>,
    met: Option<(i64, i128)>,
) -> RowView {
    let shown = |n: &str| super::people::shown_name(n).into_owned();
    let mut row = bare_row(id.0, shown(&steam_name), &steam_name, "");
    row.steam_id = Some(id);
    row.second = None;
    row.character_name = character.as_deref().map(shown);
    row.met = met;
    row.quiet = false;
    row
}

/// The players whose attributes the stat check found invalid: the row's
/// key, the player as a message names them, and the first reason.
pub fn invalid_stats(s: &Snapshot) -> Vec<(u64, String, String)> {
    #[allow(unused_mut)]
    let mut out = Vec::new();
    #[cfg(feature = "game")]
    {
        let shown = |n: &str| super::people::shown_name(n).into_owned();
        let mut look = |key: u64, steam: Option<&str>, p: &crate::game::SessionPlayer| {
            let found = game_side::report(p);
            if let Some(why) = found.invalid.first() {
                let character = shown(&p.data.name);
                let who = match steam {
                    Some(steam) => called(&shown(steam), Some(&character)),
                    None => character,
                };
                out.push((key, who, why.clone()));
            }
        };
        for peer in &s.peers {
            if let Some(p) = game_side::player(&peer.character) {
                look(peer.steam_id.0, peer.name.as_deref(), p);
            }
        }
        for g in &s.game_rows {
            look(g.player.slot, None, &g.player);
        }
    }
    let _ = s;
    out
}

/// The rows of the Session page, in the snapshot's order: the live
/// sessions, then players still connecting, then players the game has
/// without a session. `full` says which rows (by key) show the character
/// in full: only those get a [`Sheet`].
pub fn rows(s: &Snapshot, lead: LeadName, full: &dyn Fn(u64) -> bool) -> Vec<RowView> {
    build(s, lead, full).rows
}

/// The rows of a snapshot, and what [`invalid_stats`] says of it, with
/// the stat check run once for each player.
pub struct Built {
    pub rows: Vec<RowView>,
    pub invalid: Vec<(u64, String, String)>,
}

/// [`rows`] and [`invalid_stats`] at once.
pub fn build(s: &Snapshot, lead: LeadName, full: &dyn Fn(u64) -> bool) -> Built {
    #[allow(unused_mut)]
    let mut invalid = Vec::new();
    #[allow(unused_mut)]
    let mut out = Vec::with_capacity(s.peers.len());
    for p in &s.peers {
        let (row, why) = peer_row(p, &s.alerts, lead, full(p.steam_id.0));
        if let Some(why) = why {
            let character = row.character_name.clone().unwrap_or_default();
            let who = if p.name.is_some() {
                called(&row.steam_name, Some(&character))
            } else {
                character
            };
            invalid.push((row.key, who, why));
        }
        out.push(row);
    }
    #[cfg(feature = "game")]
    {
        for who in &s.conn_rows {
            let raw = who.name.clone().unwrap_or_else(|| who.steam_id.to_string());
            let name = who.name.as_deref().map_or_else(
                || raw.clone(),
                |n| super::people::shown_name(n).into_owned(),
            );
            let mut row = bare_row(who.steam_id.0, name, &raw, "Connecting…");
            row.path = Some(PathView {
                path: Path::Plain,
                text: "waiting".into(),
                tip: "The game lists this player; Steam has no session with them yet".into(),
            });
            out.push(row);
        }
        for g in &s.game_rows {
            let p = &g.player;
            let unreadable = s.alerts.iter().any(
                |a| matches!(a, Alert::GameOnly { slot, unreadable: true, .. } if *slot == p.slot),
            );
            let state = if g.leaving {
                "Leaving"
            } else if unreadable {
                "In your world, no connection; the game's ID for them can't be read"
            } else {
                "In your world, no connection"
            };
            // Slots are 1 to 5: far below any Steam ID.
            let name = super::people::shown_name(&p.data.name).into_owned();
            let mut row = bare_row(p.slot, name.clone(), &p.data.name, state);
            let found = game_side::report(p);
            row.character = Some(game_side::character(p, &found));
            row.sheet = full(p.slot).then(|| game_side::sheet(p, &found));
            row.badges = game_side::stat_badges(&found);
            row.quiet = g.leaving;
            if let Some(why) = found.invalid.into_iter().next() {
                invalid.push((p.slot, name, why));
            }
            if s.alerts
                .iter()
                .any(|a| matches!(a, Alert::BlockedIdInGame { slot, .. } if *slot == p.slot))
            {
                row.lines.push(Line {
                    bad: true,
                    text: "A player on your block list is in your world without a connection"
                        .into(),
                });
            }
            out.push(row);
        }
    }
    Built { rows: out, invalid }
}

/// The keys of the rows that can show a character in full: those [`rows`]
/// asks its `full` about.
pub fn character_keys(s: &Snapshot) -> Vec<u64> {
    #[allow(unused_mut)]
    let mut out: Vec<u64> = s.peers.iter().map(|p| p.steam_id.0).collect();
    #[cfg(feature = "game")]
    out.extend(s.game_rows.iter().map(|g| g.player.slot));
    out
}

/// The game's slots and who is in each, for the game-only rows (keyed by
/// slot): the character's name and the game's handle of their connection.
pub type Occupant = (u64, String, Option<u64>);

/// Who is in each game-only row's slot.
pub fn occupants(s: &Snapshot) -> Vec<Occupant> {
    #[allow(unused_mut)]
    let mut out = Vec::new();
    #[cfg(feature = "game")]
    {
        for g in &s.game_rows {
            let p = &g.player;
            out.push((p.slot, p.data.name.clone(), p.net_handle));
        }
    }
    let _ = s;
    out
}

/// The slots in `now` that someone else holds than the one last seen
/// there (`seen`, which keeps the last occupant of every slot and is
/// brought up to date). A slot that empties keeps its last occupant, so
/// a player who gets a session and loses it again is the same one. A
/// handle counts only when both are known.
pub fn new_occupants(seen: &mut HashMap<u64, (String, Option<u64>)>, now: &[Occupant]) -> Vec<u64> {
    let mut changed = Vec::new();
    for (slot, name, handle) in now {
        let other = seen.get(slot).is_some_and(|(was, was_handle)| {
            was != name || matches!((was_handle, handle), (Some(a), Some(b)) if a != b)
        });
        if other {
            changed.push(*slot);
        }
        seen.insert(*slot, (name.clone(), *handle));
    }
    changed
}

// ---------------------------------------------------------------------------
// The Details panel's connection facts
// ---------------------------------------------------------------------------

/// One group of facts in the Details panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Section {
    /// Empty for the first group.
    pub title: &'static str,
    /// Label and value, one per line.
    pub facts: Vec<(String, String)>,
    /// Sentences under the facts.
    pub notes: Vec<String>,
    /// Shown folded until asked for.
    pub folded: bool,
}

fn yes_no(yes: bool) -> String {
    if yes { "yes" } else { "no" }.into()
}

/// A whole number with a space between the thousands ("6 480").
fn spaced(n: f64) -> String {
    let digits = format!("{:.0}", n.abs());
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            // A no-break space: a wrapped line never splits the number.
            out.push('\u{a0}');
        }
        out.push(c);
    }
    if n < 0.0 { format!("-{out}") } else { out }
}

/// Everything measured and concluded about the connection to player `id`,
/// for the Details panel: the figures, the path, the place, what the alerts
/// say in full, and (folded) what each relay detector saw and the relay's
/// endpoints. Empty when the player has no session.
pub fn connection(s: &Snapshot, id: SteamId) -> Vec<Section> {
    let Some(p) = s.peers.iter().find(|p| p.steam_id == id) else {
        return Vec::new();
    };
    let a = from_alerts(id, &s.alerts);
    let fact = |label: &str, value: String| (label.to_owned(), value);
    let mut out = Vec::new();

    // The figures.
    let mut facts = Vec::new();
    match &p.rtt {
        Some(r) => {
            facts.push(fact("Ping, typical", format!("{:.0} ms", r.median)));
            facts.push(fact(
                "Lowest / highest",
                format!("{:.0} / {:.0} ms", r.min, r.max),
            ));
            facts.push(fact("Measurements", r.n.to_string()));
        }
        None => facts.push(fact("Ping", "not measured yet".into())),
    }
    if let Some(j) = p.jitter_ms {
        facts.push(fact("Jitter", format!("{j:.0} ms")));
    }
    match p.loss {
        Loss::NoReply(Some(x)) => facts.push(fact("Checks with no reply", format!("{x:.0} %"))),
        Loss::TcpResend(Some(x)) => facts.push(fact("Data sent again", format!("{x:.0} %"))),
        Loss::NoReply(None) | Loss::TcpResend(None) => {}
    }
    if let (Some(i), Some(o)) = (p.pps_in, p.pps_out) {
        facts.push(fact("Packets in / out", format!("{i:.0} / {o:.0} per s")));
    }
    match p.state {
        SessionState::Active => {}
        SessionState::Unseen => facts.push(fact("Session", "active, no data arriving".into())),
        SessionState::Connecting => facts.push(fact("Session", "connecting".into())),
        SessionState::Ended => facts.push(fact("Session", "ended".into())),
    }
    out.push(Section {
        facts,
        ..Section::default()
    });

    // The path.
    let view = path_view(p);
    let relay_words = || view.text.clone();
    let mut facts = Vec::new();
    let mut notes = Vec::new();
    match a.one_sided {
        Some(OneSided::TheirsDirect) => {
            facts.push(fact("Yours to them", relay_words()));
            facts.push(fact("Theirs to you", "direct".into()));
        }
        Some(OneSided::YoursDirect) => {
            facts.push(fact("Yours to them", "direct".into()));
            facts.push(fact("Theirs to you", relay_words()));
        }
        None => facts.push(fact(
            "Route",
            match p.relay {
                RelayKind::Direct => "direct".into(),
                RelayKind::Relayed | RelayKind::FlagOnly => "through a Steam relay".into(),
                RelayKind::Tcp => "TCP fallback, direct".into(),
            },
        )),
    }
    if a.one_sided.is_some() {
        notes.push(
            "Each side's ping times a different route, so this player may see you sooner \
             or later than you see them."
                .into(),
        );
    }
    if matches!(p.relay, RelayKind::Relayed | RelayKind::FlagOnly) || a.one_sided.is_some() {
        facts.push(fact(
            "Relay",
            p.relay_place
                .clone()
                .unwrap_or_else(|| "not found yet".into()),
        ));
    }
    if p.relay == RelayKind::Tcp {
        notes.push(view.tip.clone());
    }
    out.push(Section {
        title: "Path",
        facts,
        notes,
        folded: false,
    });

    // The place.
    let untrusted = a.untrusted.is_some() || p.place_ruled_out;
    let mut facts = Vec::new();
    let mut notes = Vec::new();
    match (p.place_name.as_ref().or(p.place.as_ref()), untrusted) {
        (Some(place), true) => {
            facts.push(fact("Location database says", place.clone()));
            // A network tag's own note says how far the ping allows.
            let tagged = p.tags.iter().any(|t| matches!(t, PlaceTag::Network(_)));
            notes.push(match a.untrusted.flatten().filter(|_| !tagged) {
                Some(km) => format!(
                    "That can't be where the player is. The ping puts them within {}\u{a0}km of you.",
                    spaced(km)
                ),
                None => "That can't be where the player is.".into(),
            });
        }
        (Some(place), false) => facts.push(fact(PLACE_FACT, place.clone())),
        (None, _) => facts.push(fact(PLACE_FACT, "not known".into())),
    }
    if let Some(km) = p.distance_km {
        facts.push(fact("Distance", format!("{} km", spaced(km))));
    }
    if let Some(ms) = p.bound_ms {
        facts.push(fact("Fastest possible ping", format!("{ms:.0} ms")));
    }
    if let Some(x) = p.infl {
        facts.push(fact("Above that by", format!("{x:.1}×")));
    }
    notes.extend(tag_badges(p, &a).into_iter().map(|b| b.tip));
    out.push(Section {
        title: "Place",
        facts,
        notes,
        folded: false,
    });

    // The relay's details, for the folded part.
    let relay = s.relays.iter().find(|d| d.who.steam_id == id);

    // What needs attention, in full.
    let mut notes: Vec<String> = a.lines.iter().map(|l| l.text.clone()).collect();
    notes.extend(a.badges.iter().map(|b| b.tip.clone()));
    let rules = s.alerts.iter().find_map(|x| match x {
        Alert::Blocked { who, rules, .. } if who.steam_id == id => Some(*rules),
        _ => None,
    });
    let mut facts = Vec::new();
    if let Some(n) = rules {
        facts.push(fact("Firewall rules against them", n.to_string()));
    }
    if !notes.is_empty() || !facts.is_empty() {
        out.push(Section {
            title: "Alerts",
            facts,
            notes,
            folded: false,
        });
    }

    // What each relay detector saw, and the relay's endpoints.
    let e = &p.evidence;
    let mut facts = vec![fact("Steam's relay flag", yes_no(e.flag))];
    if let Some(d) = relay {
        if let Some(place) = &d.place {
            if let Some(site) = &place.site {
                let host = if site.valve_hosted {
                    "Valve"
                } else {
                    "partner-hosted"
                };
                facts.push(fact(
                    "Relay site",
                    format!("{} ({}, {host})", site.desc, site.code),
                ));
            }
            if let Some(km) = place.distance_km {
                facts.push(fact("Distance to the relay", format!("{} km", spaced(km))));
            }
        }
        for (i, ep) in d.endpoints.iter().enumerate() {
            let role = match ep.role {
                crate::relay::Role::Stun => "checks",
                crate::relay::Role::Wrapped => "game data",
            };
            facts.push(fact(
                &format!("Relay endpoint {}, {role}", i + 1),
                format!("{:.0} / {:.0} per s", ep.pps_in, ep.pps_out),
            ));
        }
    }
    out.push(Section {
        title: "Advanced",
        facts,
        notes: Vec::new(),
        folded: true,
    });
    out
}

// ---------------------------------------------------------------------------
// The session's own messages
// ---------------------------------------------------------------------------

/// The messages about the whole session, for the strip under the bar.
pub fn strips(s: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(l) = &s.leaving {
        let text = match l.peers.len() {
            0 => "Leaving the session…".to_owned(),
            1 => "Leaving the session: waiting for Steam to let go of 1 player".to_owned(),
            n => format!("Leaving the session: waiting for Steam to let go of {n} players"),
        };
        // A leave through the game says so (`actions.rs`).
        #[cfg(feature = "actions")]
        let text = super::actions::leaving_strip(&s.actions).unwrap_or(text);
        out.push(text);
    }
    if let Some(st) = &s.own.stall {
        let when = if st.active {
            "are stalling together".to_owned()
        } else {
            format!("stalled together {} s ago", st.secs_ago)
        };
        out.push(format!(
            "{} players {when}: {}",
            st.players,
            st.verdict.text()
        ));
    }
    out
}

/// The footer's facts about your own connection.
pub fn foot_items(own: &OwnConnection) -> Vec<FootItem> {
    let probes: Vec<&ProbeView> = own.router.iter().chain(own.relay.iter()).collect();
    if probes.is_empty() {
        return Vec::new();
    }
    let (lost, sent) = probes
        .iter()
        .fold((0, 0), |(l, n), p| (l + p.lost, n + p.sent));
    let losing = sent > 0 && 100.0 * lost as f64 / sent as f64 > OWN_LOSS_PCT;
    let stalling = own.stall.is_some_and(|s| s.active);
    let unsteady = losing || stalling;
    let mut out = vec![FootItem {
        label: "Your connection".into(),
        value: if unsteady { "unsteady" } else { "steady" }.into(),
        warn: unsteady,
    }];
    let mut probe = |label: String, p: &ProbeView| {
        out.push(FootItem {
            label,
            value: p
                .median_ms
                .map_or("no answer".to_owned(), |ms| format!("{ms:.0} ms")),
            warn: p.median_ms.is_none(),
        });
    };
    if let Some(p) = &own.router {
        probe("Router".into(), p);
    }
    if let Some(p) = &own.relay {
        probe(
            // The site by its city ("Seattle"), not Valve's code ("sea").
            match own.relay_site {
                Some(code) => format!(
                    "Valve relay, {}",
                    super::connection::city(code).unwrap_or(code)
                ),
                None => "Valve relay".into(),
            },
            p,
        );
    }
    out
}

// ---------------------------------------------------------------------------
// The last minute of ping
// ---------------------------------------------------------------------------

/// One player's recent pings: (seconds on the window's clock, ms).
#[derive(Default)]
struct Trace {
    /// The newest sample counted (the player's sample counter, with
    /// `Summary::n` and `Summary::last` for a source that does not count):
    /// a snapshot without a new sample adds no point, and a new sample of
    /// the same value does.
    seen: Option<(u64, usize, f64)>,
    samples: VecDeque<(f64, f32)>,
}

/// The last [`HISTORY_S`] seconds of every current player's ping, one
/// point per new measurement.
#[derive(Default)]
pub struct PingHistory {
    by: HashMap<SteamId, Trace>,
}

impl PingHistory {
    /// Take in a snapshot that arrived at `now` (seconds on any steady
    /// clock): add each player's newest ping, drop points older than the
    /// window and players who are gone.
    pub fn note(&mut self, s: &Snapshot, now: f64) {
        self.by
            .retain(|id, _| s.peers.iter().any(|p| p.steam_id == *id));
        for p in &s.peers {
            let trace = self.by.entry(p.steam_id).or_default();
            if let Some(rtt) = p.rtt {
                let newest = (p.rtt_seq, rtt.n, rtt.last);
                if trace.seen != Some(newest) {
                    trace.seen = Some(newest);
                    trace.samples.push_back((now, rtt.last as f32));
                }
            }
            while trace
                .samples
                .front()
                .is_some_and(|(t, _)| now - t > HISTORY_S)
            {
                trace.samples.pop_front();
            }
        }
    }

    /// The player's points, oldest first.
    pub fn samples(&self, id: SteamId) -> impl Iterator<Item = (f64, f32)> + '_ {
        self.by
            .get(&id)
            .into_iter()
            .flat_map(|t| t.samples.iter().copied())
    }
}

/// Rows for the tests of the files that draw them.
#[cfg(test)]
pub mod tests_support {
    use super::{Loss, PeerRow, RelayKind, RowView, SessionState, SteamId};
    use crate::relay::Evidence;
    use crate::stats::Summary;

    /// A summary of `n` measurements, all `median` but the last.
    pub fn summary(median: f64, n: usize, last: f64) -> Summary {
        Summary {
            n,
            last,
            mean: median,
            median,
            p95: median,
            min: median,
            max: median,
            stddev: 0.0,
            ipdv: 0.0,
        }
    }

    /// A direct, active session with a steady 42 ms ping.
    pub fn peer(id: u64, name: &str) -> PeerRow {
        PeerRow {
            steam_id: SteamId(id),
            name: Some(name.to_owned()),
            state: SessionState::Active,
            blocked: false,
            relay: RelayKind::Direct,
            evidence: Evidence::default(),
            rtt: Some(summary(42.0, 10, 41.0)),
            jitter_ms: Some(3.0),
            loss: Loss::NoReply(Some(0.0)),
            pps_in: None,
            pps_out: None,
            place: Some("CA-ON".into()),
            place_name: Some("Canada, Ontario".into()),
            tags: Vec::new(),
            relay_place: None,
            distance_km: None,
            bound_ms: None,
            infl: None,
            place_ruled_out: false,
            avatar: None,
            rtt_seq: 0,
            #[cfg(feature = "game")]
            character: crate::view::CharState::NotRead,
            owner: crate::view::OwnerState::Unknown,
        }
    }

    /// A player with a session and nothing else known.
    pub fn plain_row(id: u64, name: &str) -> RowView {
        let mut row = super::bare_row(id, name.to_owned(), name, "");
        row.steam_id = Some(SteamId(id));
        row.second = None;
        row.quiet = false;
        row
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::{peer, summary};
    use super::*;
    use crate::view::{PlaceCause, StallView, Who};

    fn who(id: u64) -> Who {
        Who {
            steam_id: SteamId(id),
            name: None,
        }
    }

    /// A lent copy gets its badge in every window build, with or without
    /// the game reader, naming the lender and whether
    /// only an earlier run saw it.
    #[test]
    fn a_shared_copy_has_its_badge_in_every_build() {
        use crate::view::OwnerState;
        let mut p = peer(7, "Ashen Kestrel");
        let badge = |p: &crate::view::PeerRow| {
            peer_row(p, &[], LeadName::Steam, false)
                .0
                .badges
                .into_iter()
                .find(|b| b.text == "shared copy")
        };
        assert!(badge(&p).is_none());
        p.owner = OwnerState::SharedBy {
            lender: Who {
                steam_id: SteamId(9),
                name: Some("Brine Abbot".into()),
            },
            remembered: false,
        };
        let b = badge(&p).expect("a shared-copy badge");
        assert_eq!(b.opens, Some(Opens::History));
        assert!(b.tip.contains("lent by Brine Abbot."), "{}", b.tip);
        p.owner = OwnerState::SharedBy {
            lender: who(9),
            remembered: true,
        };
        let tip = badge(&p).expect("a shared-copy badge").tip;
        assert!(tip.contains("lent by 9 (seen in an earlier run)"), "{tip}");
        p.owner = OwnerState::OwnsGame;
        assert!(badge(&p).is_none());
    }

    #[test]
    fn ping_turns_warm_then_red() {
        assert_eq!(ping_tone(42.0), PingTone::Neutral);
        assert_eq!(ping_tone(149.4), PingTone::Neutral);
        assert_eq!(ping_tone(150.0), PingTone::Warm);
        assert_eq!(ping_tone(282.4), PingTone::Warm);
        assert_eq!(ping_tone(283.0), PingTone::Bad);
        // The colour follows the figure as drawn: 149.6 reads "150".
        assert_eq!(ping_tone(149.6), PingTone::Warm);
        assert_eq!(ping_tone(282.6), PingTone::Bad);
    }

    #[test]
    fn a_plain_session_is_a_quiet_row_with_the_steam_name_in_front() {
        let s = Snapshot {
            peers: vec![peer(7, "Ashen Kestrel")],
            ..Snapshot::default()
        };
        let rows = rows(&s, LeadName::Character, &|_| false);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(
            (r.lead.as_str(), r.second.as_deref()),
            ("Ashen Kestrel", None)
        );
        assert_eq!(r.initials, "AS");
        assert_eq!(r.ping, Some(42.0));
        assert!(!r.unstable && !r.quiet && r.lines.is_empty() && r.badges.is_empty());
        assert_eq!(r.path.as_ref().map(|p| p.text.as_str()), Some("direct"));
    }

    #[test]
    fn what_needs_action_is_a_line_and_the_rest_a_badge() {
        let mut p = peer(7, "Pale Lantern");
        p.tags = vec![PlaceTag::Network(NetKind::Vpn), PlaceTag::SharedExit];
        p.jitter_ms = Some(41.0);
        p.rtt = Some(summary(301.0, 5, 300.0));
        let s = Snapshot {
            peers: vec![p, peer(8, "Other")],
            alerts: vec![
                Alert::Blocked {
                    who: who(7),
                    by: BlockedBy::List {
                        note: "macro user".into(),
                    },
                    rules: 2,
                    waiting: false,
                },
                Alert::PlaceUntrusted {
                    who: who(7),
                    cause: PlaceCause::Network(NetKind::Vpn),
                    cap_km: Some(900.0),
                },
                Alert::SharedExit {
                    who: who(7),
                    players: 3,
                },
                Alert::SharedRelay { who: who(7) },
                Alert::Unseen {
                    who: who(8),
                    secs: 12,
                },
                Alert::TcpNote,
            ],
            ..Snapshot::default()
        };
        let rows = rows(&s, LeadName::Character, &|_| false);
        let r = &rows[0];
        assert_eq!(r.lines.len(), 1);
        assert!(r.lines[0].bad && r.lines[0].text.contains("macro user"));
        let badges: Vec<&str> = r.badges.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(badges, ["VPN", "shared connection", "shared relay"]);
        assert_eq!(r.badges[0].tone, Tone::Warn);
        assert!(r.badges[0].tip.contains("900\u{a0}km"));
        assert!(r.badges[1].tip.starts_with("3 different"));
        // A network's place is shown, with the badge saying whose it is.
        assert_eq!(r.place, "Canada, Ontario");
        assert!(r.place_tip.as_deref().unwrap().contains("VPN network"));
        assert_eq!(r.ping_tone, PingTone::Bad);
        assert!(r.unstable);
        // The other player's alert stays on their own row.
        assert_eq!(rows[1].lines.len(), 1);
        assert_eq!(rows[1].lines[0].text, "No data arriving for 12 s");
        assert!(!rows[1].lines[0].bad);
    }

    #[test]
    fn the_path_tag_names_the_relay_site_when_it_is_known() {
        let mut p = peer(1, "A");
        p.relay = RelayKind::Relayed;
        p.relay_place = Some("fra Frankfurt".into());
        assert_eq!(path_view(&p).text, "relay · fra");
        p.relay_place = Some("? Germany".into());
        assert_eq!(path_view(&p).text, "relay");
        p.relay_place = None;
        assert_eq!(path_view(&p).path, Path::Relayed);
        p.relay = RelayKind::Tcp;
        assert_eq!(path_view(&p).path, Path::Plain);
    }

    #[test]
    fn a_connecting_session_is_muted_and_says_so() {
        let mut p = peer(1, "Hollow Tide");
        p.state = SessionState::Connecting;
        p.rtt = None;
        p.place = None;
        p.place_name = None;
        let r = peer_row(&p, &[], LeadName::Character, false).0;
        assert!(r.quiet);
        assert_eq!(r.second.as_deref(), Some("Connecting…"));
        assert_eq!((r.ping, r.place.as_str()), (None, ""));
    }

    #[cfg(feature = "game")]
    #[test]
    fn equipment_has_an_outline_and_the_number_of_its_picture() {
        use crate::game::{Equipment, PlayerData, SessionPlayer};
        let p = SessionPlayer {
            slot: 1,
            character_type: 1,
            team_type: 2,
            data: PlayerData {
                covenant: 2,
                // A male character (0 is female).
                gender: 1,
                equipment: Equipment {
                    // Lothric Knight Sword +10; Black Knight Shield +5.
                    right_hand: [2_060_010, 0, 0],
                    left_hand: [21_100_005, 0, 0],
                    head: 19_000_000,
                    rings: [20_033, 0, 0, 0],
                    ..Equipment::default()
                },
                ..PlayerData::default()
            },
            net_handle: None,
        };
        let sheet = game_side::sheet(&p, &game_side::report(&p));
        let seen: Vec<(&str, Icon, Option<u16>)> = sheet
            .items
            .iter()
            .map(|i| (i.slot, i.glyph, i.picture))
            .collect();
        assert_eq!(seen[0], ("Right hand 1", Icon::Sword, Some(1018)));
        assert_eq!((seen[1].0, seen[1].1), ("Left hand 1", Icon::Shield));
        assert_eq!((seen[2].0, seen[2].1), ("Head", Icon::Helm));
        assert_eq!((seen[3].0, seen[3].1), ("Ring 1", Icon::Ring));
        // Each keeps its place on the equipment grid.
        let places: Vec<_> = sheet.items.iter().map(Item::place).collect();
        assert_eq!(
            places,
            [Some((0, 0)), Some((1, 0)), Some((2, 0)), Some((3, 0))]
        );
        // A ring in the third slot stays in the third column.
        let mut third = p.clone();
        third.data.equipment.rings = [0, 0, 20_033, 0];
        let ring = game_side::sheet(&third, &game_side::report(&third))
            .items
            .pop()
            .unwrap();
        assert_eq!((ring.slot, ring.place()), ("Ring 3", Some((3, 2))));
        // Every one of these has a picture in the game.
        assert!(seen.iter().all(|s| s.2.is_some()), "{seen:?}");
        // A Warrior of Sunlight: the covenant's own picture.
        assert_eq!(
            game_side::character(&p, &game_side::report(&p)).covenant_picture,
            Some(5136)
        );
        let mut none = p.clone();
        none.data.covenant = 0;
        assert_eq!(
            game_side::character(&none, &game_side::report(&none)).covenant_picture,
            None
        );
    }

    #[cfg(feature = "game")]
    #[test]
    fn with_a_character_the_lead_setting_picks_the_name_in_front() {
        use crate::game::{PlayerData, SessionPlayer};
        use crate::view::{CharState, GameRow, OwnerState};
        let player = |team, covenant, name: &str| SessionPlayer {
            slot: 2,
            character_type: 1,
            team_type: team,
            data: PlayerData {
                name: name.to_owned(),
                soul_level: 125,
                covenant,
                ..PlayerData::default()
            },
            net_handle: None,
        };
        let mut p = peer(7, "Ashen Kestrel");
        p.character = CharState::InWorld(Box::new(player(2, 2, "Sir Aldric")));
        p.owner = OwnerState::SharedBy {
            lender: who(9),
            remembered: false,
        };
        let r = peer_row(&p, &[], LeadName::Character, false).0;
        assert_eq!(
            (r.lead.as_str(), r.second.as_deref()),
            ("Sir Aldric", Some("Ashen Kestrel"))
        );
        // The avatar's letters stay the Steam name's.
        assert_eq!(r.initials, "AS");
        let c = r.character.expect("a character");
        assert_eq!((c.side, c.level), (Side::Sunlight, 125));
        assert_eq!(c.covenant.as_deref(), Some("Warriors of Sunlight"));
        assert_eq!(
            r.badges.last().map(|b| b.text.as_str()),
            Some("shared copy")
        );
        let r = peer_row(&p, &[], LeadName::Steam, false).0;
        assert_eq!(
            (r.lead.as_str(), r.second.as_deref()),
            ("Ashen Kestrel", Some("Sir Aldric"))
        );

        assert_eq!(game_side::side(&player(1, 0, "x")).0, Side::Host);
        assert_eq!(
            game_side::side(&player(4, 0, "x")),
            (Side::Host, "Host, hollow".into())
        );
        assert_eq!(game_side::side(&player(2, 0, "x")).0, Side::White);
        assert_eq!(game_side::side(&player(16, 5, "x")).0, Side::Invader);
        // Area defenders invade too, in their own colour.
        assert_eq!(game_side::side(&player(17, 6, "x")).0, Side::Guard);
        assert_eq!(game_side::side(&player(18, 7, "x")).0, Side::Guard);
        assert_eq!(game_side::side(&player(31, 3, "x")).0, Side::Mad);
        assert_eq!(
            game_side::side(&player(29, 0, "x")),
            (Side::Other, "Arena".into())
        );
        // A blue is a phantom called as a defender: a Blade of the
        // Darkmoon (7) or a Blue Sentinel (21). By a white sign (1) a
        // member of either covenant is a white phantom.
        let mut blue = player(2, 9, "x");
        blue.data.invade_type = 1;
        assert_eq!(game_side::side(&blue).0, Side::White);
        blue.data.invade_type = 21;
        assert_eq!(game_side::side(&blue).0, Side::Blue);
        let mut blade = player(2, 1, "x");
        blade.data.invade_type = 7;
        assert_eq!(game_side::side(&blade).0, Side::Blue);

        // Players the game has without a session come after the sessions.
        let s = Snapshot {
            peers: vec![p],
            conn_rows: vec![who(3)],
            game_rows: vec![GameRow {
                player: Box::new(player(16, 0, "Ysolde")),
                leaving: false,
            }],
            alerts: vec![Alert::BlockedIdInGame {
                name: "Ysolde".into(),
                slot: 2,
            }],
            ..Snapshot::default()
        };
        let rows = rows(&s, LeadName::Character, &|_| false);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].second.as_deref(), Some("Connecting…"));
        assert_eq!(rows[1].lead, "3");
        assert_eq!(rows[2].lead, "Ysolde");
        assert!(rows[2].lines[0].bad && !rows[2].quiet);
        assert!(rows[2].path.is_none());
        // The rows and the stat check's findings come from one pass, the
        // same findings as on their own.
        let built = build(&s, LeadName::Character, &|_| false);
        assert_eq!(built.rows, rows);
        assert_eq!(built.invalid, invalid_stats(&s));
        let keys: Vec<u64> = built.invalid.iter().map(|f| f.0).collect();
        assert_eq!(keys, [7, 2]);
        assert_eq!(
            built.invalid[0].1,
            called("Ashen Kestrel", Some("Sir Aldric"))
        );
        assert_eq!(built.invalid[1].1, "Ysolde");
        assert_eq!(occupants(&s), [(2, "Ysolde".to_owned(), None)]);
    }

    #[test]
    fn jitter_and_loss_are_high_by_the_figure_as_shown() {
        assert!(!jitter_high(20.3), "reads 20 ms");
        assert!(!jitter_high(20.5), "reads 20 ms");
        assert!(jitter_high(20.6));
        assert!(!loss_high(5.4));
        assert!(loss_high(5.6));
        let mut p = peer(7, "A");
        p.jitter_ms = Some(20.3);
        p.loss = Loss::NoReply(Some(5.2));
        assert!(!peer_row(&p, &[], LeadName::Character, false).0.unstable);
        p.jitter_ms = Some(21.0);
        assert!(peer_row(&p, &[], LeadName::Character, false).0.unstable);
    }

    #[test]
    fn initials_come_from_the_name_as_stored() {
        assert_eq!(initials("Ashen Kestrel"), "AS");
        // A blank or invisible name has none ("(no name)" is not one).
        assert_eq!(initials(""), "?");
        assert_eq!(initials(" \u{200B}\u{3164} "), "?");
        // Right to left: the first letters in the order of the text.
        assert_eq!(initials("\u{5E9}\u{5DC}\u{5D5}\u{5DD}"), "\u{5E9}\u{5DC}");
        let mut p = peer(7, "\u{200B}");
        assert_eq!(
            peer_row(&p, &[], LeadName::Character, false).0.initials,
            "?"
        );
        p.name = None;
        assert_eq!(
            peer_row(&p, &[], LeadName::Character, false).0.initials,
            "7"
        );
        let known = known_row(SteamId(9), "  ".into(), None, None);
        assert_eq!(known.initials, "?");
    }

    #[test]
    fn a_slot_taken_by_someone_else_is_told() {
        let mut seen = HashMap::new();
        let at = |slot, name: &str, handle| (slot, name.to_owned(), handle);
        assert!(new_occupants(&mut seen, &[at(2, "Ysolde", None)]).is_empty());
        // The same player, and their handle once it is read.
        assert!(new_occupants(&mut seen, &[at(2, "Ysolde", Some(5))]).is_empty());
        // The slot empties and the same player is back: not new.
        assert!(new_occupants(&mut seen, &[]).is_empty());
        assert!(new_occupants(&mut seen, &[at(2, "Ysolde", Some(5))]).is_empty());
        // Someone else in the slot, by name or by handle.
        assert_eq!(new_occupants(&mut seen, &[at(2, "Orbeck", Some(5))]), [2]);
        assert_eq!(new_occupants(&mut seen, &[at(2, "Orbeck", Some(6))]), [2]);
        assert!(new_occupants(&mut seen, &[at(3, "Orbeck", None)]).is_empty());
    }

    #[test]
    fn the_footer_says_steady_until_probes_are_lost() {
        assert!(foot_items(&OwnConnection::default()).is_empty());
        let probe = |ms, lost| {
            Some(ProbeView {
                median_ms: ms,
                lost,
                sent: 30,
                newest: [None; ProbeView::NEWEST],
            })
        };
        let mut own = OwnConnection {
            router: probe(Some(1.2), 0),
            relay: probe(Some(18.4), 1),
            relay_site: Some("ord"),
            stall: None,
        };
        let items = foot_items(&own);
        let text: Vec<(&str, &str)> = items
            .iter()
            .map(|i| (i.label.as_str(), i.value.as_str()))
            .collect();
        assert_eq!(
            text,
            [
                ("Your connection", "steady"),
                ("Router", "1 ms"),
                ("Valve relay, Chicago", "18 ms")
            ]
        );
        assert!(items.iter().all(|i| !i.warn));
        own.relay = probe(None, 30);
        let items = foot_items(&own);
        assert_eq!(items[0].value, "unsteady");
        assert_eq!(items[2].value, "no answer");
        assert!(items[0].warn && items[2].warn);
    }

    #[test]
    fn a_stall_is_a_strip_for_the_whole_session() {
        let mut s = Snapshot::default();
        assert!(strips(&s).is_empty());
        s.own.stall = Some(StallView {
            players: 3,
            secs_ago: 4,
            active: false,
            verdict: crate::baseline::Verdict::LocalNetwork,
        });
        let strips = strips(&s);
        assert_eq!(strips.len(), 1);
        assert!(strips[0].starts_with("3 players stalled together 4 s ago: your local network"));
    }

    #[test]
    fn the_history_keeps_one_point_per_new_measurement_for_a_minute() {
        let mut h = PingHistory::default();
        let mut s = Snapshot {
            peers: vec![peer(7, "A")],
            ..Snapshot::default()
        };
        h.note(&s, 0.0);
        // No new measurement: no new point.
        h.note(&s, 1.0);
        assert_eq!(h.samples(SteamId(7)).count(), 1);
        s.peers[0].rtt = Some(summary(42.0, 11, 44.0));
        h.note(&s, 2.0);
        assert_eq!(
            h.samples(SteamId(7)).collect::<Vec<_>>(),
            [(0.0, 41.0), (2.0, 44.0)]
        );
        // A minute on, the first point has left; a player who left is forgotten.
        s.peers[0].rtt = Some(summary(42.0, 12, 40.0));
        h.note(&s, 61.0);
        assert_eq!(h.samples(SteamId(7)).count(), 2);
        s.peers.clear();
        h.note(&s, 62.0);
        assert_eq!(h.samples(SteamId(7)).count(), 0);
    }
}
