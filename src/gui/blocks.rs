//! The Blocks page: every kind of block in one table.
//!
//! - **ds3sm**: ds3sm's own list (the player history), enforced by ds3sm.
//! - **Steam**: the accounts blocked on Steam, as the monitor reads them
//!   while the game runs. Steam lets no program block or unblock: the row
//!   opens the profile, where the user does it.
//! - **Temporary**: Steam blocks ds3sm keeps track of, so the user remembers
//!   to remove them (`tempblock.rs`). The page reminds of those still on
//!   Steam; so does the count on the Blocks tab.
//! - **Linked**: accounts covered by a block on an account they are linked
//!   to.
//! - **Address**: blocked addresses, kept as a salted hash. The address is
//!   never shown; the row names the players it was recorded for.
//! - **Probably blocked you**: players whose sessions kept failing at once:
//!   the marks the history keeps, and the running monitor's marks of this
//!   run that it does not keep (`blocked_me_keep` off), marked "this run
//!   only". "Clear all" asks the monitor, which clears both.
//!
//! "In the game" says whether a Steam block has reached the game's own
//! copy of the list (it refreshes every 5 minutes), when the game's list is
//! read. [`rows`] works the table out from the lists and draws nothing.
//! The column titles stay at the top while the list scrolls; the keys move
//! along the rows as on the Players page.

use super::detail::{self, Action};
use super::icons::Icon;
use super::parts::{self, ButtonKind, Column, ItemKind, TableLook, Tone, Width};
use super::people::{self, Lists};
use super::players::SEARCH_W;
use super::shell;
use super::theme;
use crate::blockedme::Mark;
use crate::model::SteamId;
use crate::tempblock::Stage;
use crate::view::{TempBlockView, Who};
use eframe::egui::{self, RichText, Ui, Vec2};
use std::collections::{HashMap, HashSet};

/// The kinds of block, in the order the table lists them: what needs the
/// user first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Temporary,
    Ds3sm,
    Steam,
    Linked,
    Address,
    BlockedMe,
}

impl Kind {
    const ALL: [Kind; 6] = [
        Kind::Steam,
        Kind::Temporary,
        Kind::Ds3sm,
        Kind::Address,
        Kind::Linked,
        Kind::BlockedMe,
    ];

    const fn label(self) -> &'static str {
        match self {
            Kind::Temporary => "Temporary",
            Kind::Ds3sm => "ds3sm",
            Kind::Steam => "Steam",
            Kind::Linked => "Linked",
            Kind::Address => "Connection",
            Kind::BlockedMe => "Probably blocked you",
        }
    }
}

/// One row of the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: Kind,
    /// The account (`None`: an address block).
    pub id: Option<SteamId>,
    /// The address hash of an address block.
    pub hash: Option<[u8; 16]>,
    pub name: String,
    /// The reason or note; `note_muted`: it is a remark ("no note").
    pub note: String,
    pub note_muted: bool,
    pub last_met: String,
    /// Whether the block is in force in the game, in words, and how much
    /// it wants attention.
    pub in_game: String,
    pub in_game_tone: Tone,
    /// A temporary block that is on Steam (the reminder counts it).
    pub on_steam: bool,
}

/// What [`rows`] works from.
pub struct Sources<'a> {
    pub lists: &'a Lists,
    /// The accounts blocked on Steam (`None`: not read, no game running).
    pub steam: Option<&'a [Who]>,
    /// The game's own copy of the block list (`None`: not read).
    pub game_blocked: Option<&'a HashSet<SteamId>>,
    /// The temporary blocks as the running monitor has them (newer than
    /// the file's).
    pub live_temporary: &'a [TempBlockView],
    /// The running monitor's "probably blocked me" marks that the history
    /// does not keep: they last for this run only.
    pub run_marks: &'a [(Who, Mark)],
    pub now_ns: i128,
}

/// The remark on a "probably blocked me" mark the history does not keep.
const RUN_ONLY: &str = "this run only";

/// How long ago, for something minutes or hours old ("14 min ago").
fn since(then_ns: i128, now_ns: i128) -> String {
    let secs = (now_ns - then_ns).max(0) / 1_000_000_000;
    match secs {
        0..=89 => format!("{secs} s ago"),
        90..=5_399 => format!("{} min ago", secs / 60),
        5_400..=86_399 => format!("{} h ago", secs / 3_600),
        _ => people::ago(then_ns, now_ns),
    }
}

/// The table's rows: by kind, then by name.
pub fn rows(src: &Sources<'_>) -> Vec<Row> {
    let lists = src.lists;
    // Indexed once per read of the lists, not here each frame.
    let known = |id: &SteamId| lists.player(*id);
    let steam_names: HashMap<SteamId, &str> = src
        .steam
        .unwrap_or_default()
        .iter()
        .filter_map(|w| Some((w.steam_id, w.name.as_deref()?)))
        .collect();
    let live_names: HashMap<SteamId, &str> = src
        .live_temporary
        .iter()
        .map(|t| &t.who)
        .chain(src.run_marks.iter().map(|(w, _)| w))
        .filter_map(|w| Some((w.steam_id, w.name.as_deref()?)))
        .collect();
    let name = |id: SteamId| -> String {
        known(&id)
            .and_then(|p| p.steam_name.clone())
            .or_else(|| steam_names.get(&id).map(|n| (*n).to_owned()))
            .or_else(|| live_names.get(&id).map(|n| (*n).to_owned()))
            .unwrap_or_else(|| id.to_string())
    };
    let last_met = |id: SteamId| -> String {
        match known(&id) {
            Some(p) if p.times_met > 0 => people::ago(p.last_seen_ns, src.now_ns),
            _ => "never".to_owned(),
        }
    };
    let own_note = |id: SteamId| known(&id).and_then(|p| p.note.clone());
    let or_none = |note: Option<String>| match note {
        Some(n) if !n.is_empty() => (n, false),
        _ => ("no note".to_owned(), true),
    };
    let by_ds3sm = || ("by ds3sm".to_owned(), Tone::Neutral);
    // A Steam block against the game's list, when that is read.
    let reached = |id: SteamId| -> Option<(String, Tone)> {
        src.game_blocked.map(|set| {
            if set.contains(&id) {
                ("active".to_owned(), Tone::Neutral)
            } else {
                ("pending, up to 5 min".to_owned(), Tone::Warn)
            }
        })
    };
    let account = |kind, id, (note, note_muted), (in_game, in_game_tone)| Row {
        kind,
        id: Some(id),
        hash: None,
        name: name(id),
        note,
        note_muted,
        last_met: last_met(id),
        in_game,
        in_game_tone,
        on_steam: false,
    };

    let mut out = Vec::new();
    // Temporary blocks: the monitor's view when it has one.
    let mut temporary: HashMap<SteamId, (Stage, i128, String)> = lists
        .temporary
        .iter()
        .map(|(id, stage, at, why)| (*id, (*stage, *at, why.clone())))
        .collect();
    for t in src.live_temporary {
        let why = temporary
            .get(&t.who.steam_id)
            .map(|(_, _, why)| why.clone())
            .unwrap_or_default();
        temporary.insert(t.who.steam_id, (t.state, t.since_ns, why));
    }
    for (id, (stage, at, why)) in &temporary {
        let when = match stage {
            Stage::Requested => format!("asked for {}", since(*at, src.now_ns)),
            Stage::OnSteam | Stage::Active => format!("blocked {}", since(*at, src.now_ns)),
        };
        let note = if why.is_empty() {
            when
        } else {
            format!("{why} ({when})")
        };
        let in_game = match stage {
            Stage::Requested => ("not on Steam yet".to_owned(), Tone::Warn),
            // As a Steam block's: unknown while the game's list is not read.
            Stage::OnSteam => reached(*id).unwrap_or(("not read".to_owned(), Tone::Neutral)),
            Stage::Active => ("active".to_owned(), Tone::Neutral),
        };
        let mut row = account(Kind::Temporary, *id, (note, false), in_game);
        row.on_steam = *stage != Stage::Requested;
        out.push(row);
    }
    for b in &lists.blocks {
        let note = (!b.note.is_empty())
            .then(|| b.note.clone())
            .or_else(|| own_note(b.steam_id));
        out.push(account(Kind::Ds3sm, b.steam_id, or_none(note), by_ds3sm()));
    }
    for w in src.steam.unwrap_or_default() {
        // A temporary block is a Steam block too: listed once, as that.
        if temporary.contains_key(&w.steam_id) {
            continue;
        }
        let in_game = reached(w.steam_id).unwrap_or(("not read".to_owned(), Tone::Neutral));
        out.push(account(
            Kind::Steam,
            w.steam_id,
            or_none(own_note(w.steam_id)),
            in_game,
        ));
    }
    for (id, via, lender) in &lists.linked {
        let note = if *lender {
            format!(
                "plays on the same shared copy as {}",
                people::cut_name(&name(*via))
            )
        } else {
            format!("linked to {}", people::cut_name(&name(*via)))
        };
        out.push(account(
            Kind::Linked,
            *id,
            (note, false),
            ("by link".to_owned(), Tone::Neutral),
        ));
    }
    for a in &lists.addresses {
        let who: Vec<String> = a
            .carriers
            .iter()
            .map(|id| people::cut_name(&name(*id)))
            .collect();
        let note = match (a.note.is_empty(), who.is_empty()) {
            (false, _) => a.note.clone(),
            (true, false) => format!("recorded for {}", who.join(", ")),
            (true, true) => "for a player no longer in the history".to_owned(),
        };
        let (in_game, in_game_tone) = by_ds3sm();
        out.push(Row {
            kind: Kind::Address,
            id: None,
            hash: Some(a.hash),
            name: "Connection (hidden)".to_owned(),
            note,
            note_muted: false,
            last_met: a
                .carriers
                .first()
                .map_or_else(|| "never".to_owned(), |id| last_met(*id)),
            in_game,
            in_game_tone,
            on_steam: false,
        });
    }
    let blocked: HashSet<SteamId> = out.iter().filter_map(|r| r.id).collect();
    let attempts = |mark: &Mark| match mark.attempts {
        1 => "1 short attempt".to_owned(),
        n => format!("{n} short attempts"),
    };
    let in_game = |id: &SteamId| {
        let said = if blocked.contains(id) {
            "blocked"
        } else {
            "not blocked"
        };
        (said.to_owned(), Tone::Neutral)
    };
    for (id, mark) in &lists.blocked_me {
        let note = format!(
            "{}, last {}",
            attempts(mark),
            people::ago(mark.last_ns, src.now_ns)
        );
        out.push(account(Kind::BlockedMe, *id, (note, false), in_game(id)));
    }
    // This run's marks the history does not keep, each account once.
    let kept: HashSet<SteamId> = lists.blocked_me.iter().map(|(id, _)| *id).collect();
    for (who, mark) in src.run_marks {
        let id = who.steam_id;
        if kept.contains(&id) {
            continue;
        }
        let note = format!(
            "{}, last {} ({RUN_ONLY})",
            attempts(mark),
            since(mark.last_ns, src.now_ns)
        );
        out.push(account(Kind::BlockedMe, id, (note, false), in_game(&id)));
    }
    out.sort_by_cached_key(|r| (r.kind, r.name.to_lowercase(), r.id));
    out
}

/// What the user chose on the page.
#[derive(Default)]
pub struct State {
    search: String,
    /// The kind listed (`None`: all).
    filter: Option<Kind>,
    /// The rows shown (indexes into `Page::rows`), and what they were
    /// worked out for: the rows' version, the search and the filter.
    shown: Vec<usize>,
    shown_for: Option<(u64, String, Option<Kind>)>,
    /// The rows of each kind and the temporary blocks on Steam, for the
    /// rows' version in `counted_for`.
    counts: [usize; Kind::ALL.len()],
    on_steam: usize,
    counted_for: Option<u64>,
}

/// The rows the filter keeps and the search finds (in the name, letter
/// case ignored), as indexes into `rows`.
fn shown(rows: &[Row], search: &str, filter: Option<Kind>) -> Vec<usize> {
    let needle = search.trim().to_lowercase();
    rows.iter()
        .enumerate()
        .filter(|(_, r)| filter.is_none_or(|k| r.kind == k))
        .filter(|(_, r)| needle.is_empty() || r.name.to_lowercase().contains(&needle))
        .map(|(i, _)| i)
        .collect()
}

/// What the page shows.
pub struct Page<'a> {
    pub rows: &'a [Row],
    /// Changes whenever `rows` does.
    pub version: u64,
    /// How many accounts the game's own list holds, and the seconds until
    /// it next refreshes, when the game's list is read.
    pub game: Option<(usize, Option<f32>)>,
    /// Steam's block list is being read (the game is running).
    pub steam_read: bool,
    /// A monitor is at work: a temporary block can be started.
    pub monitored: bool,
    pub selected: Option<SteamId>,
    pub no_history: Option<&'a str>,
}

const COLUMNS: [Column; 6] = [
    Column {
        title: "Steam name",
        width: Width::Fill(1.1),
        right: false,
    },
    Column {
        title: "Kind",
        width: Width::Fixed(148.0),
        right: false,
    },
    Column {
        title: "Reason or note",
        width: Width::Fill(1.4),
        right: false,
    },
    Column {
        title: "Last met",
        width: Width::Fixed(112.0),
        right: false,
    },
    Column {
        title: "In the game",
        width: Width::Fixed(136.0),
        right: false,
    },
    Column {
        title: "",
        width: Width::Fixed(26.0),
        right: true,
    },
];

/// The "Last met" column, and the table width from which it is shown.
const LAST_MET: usize = 3;
const WIDE: f32 = 760.0;

/// The game's list holds at most this many accounts.
const GAME_LIST_MAX: usize = 1000;

fn cell_text(ui: &mut Ui, text: &str, ink: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(ink)).truncate());
}

/// What can be done about one row.
fn row_menu(ui: &mut Ui, row: &Row, page: &Page<'_>, out: &mut Vec<Action>) {
    let item = |ui: &mut Ui, kind, icon, label: &str| {
        parts::menu_item(ui, kind, Some(icon), label).clicked()
    };
    if let Some(id) = row.id {
        if item(ui, ItemKind::Plain, Icon::Panel, "Details") {
            out.push(Action::Details(id.0, Some(detail::Tab::History), None));
        }
        let profile = match row.kind {
            Kind::Steam | Kind::Temporary => "Open Steam profile to unblock",
            _ => "Open Steam profile",
        };
        if item(ui, ItemKind::Plain, Icon::User, profile) {
            out.push(Action::OpenProfile(id));
        }
        if item(ui, ItemKind::Plain, Icon::Copy, "Copy Steam ID") {
            out.push(Action::CopyId(id));
        }
        parts::menu_separator(ui);
    }
    // As messages name them: cleaned and cut (`people::cut_name`).
    let name = people::cut_name(&row.name);
    match (row.kind, row.id, row.hash) {
        (Kind::Ds3sm, Some(id), _) => {
            // The panel's note field, as the Session page's "Edit note".
            if item(ui, ItemKind::Plain, Icon::Note, "Edit note") {
                out.push(Action::Details(
                    id.0,
                    Some(detail::Tab::History),
                    Some(detail::Focus::Note),
                ));
            }
            if item(ui, ItemKind::Plain, Icon::Block, "Unblock") {
                out.push(Action::Unblock(id, name));
            }
        }
        (Kind::Steam, Some(id), _) => {
            if page.monitored {
                if item(ui, ItemKind::Plain, Icon::Clock, "Track as temporary") {
                    out.push(Action::TempBlock(id, name));
                }
            } else {
                muted_item(ui, "Unblocking is done on Steam.");
            }
        }
        (Kind::Temporary, Some(id), _) => {
            if item(ui, ItemKind::Plain, Icon::Check, "Keep as a normal block") {
                out.push(Action::KeepTemporary(id, name));
            }
        }
        (Kind::Linked, Some(id), _) => {
            if item(ui, ItemKind::Plain, Icon::Link, "Unlink") {
                out.push(Action::Unlink(id, name));
            }
        }
        (Kind::Address, _, Some(hash)) => {
            if item(ui, ItemKind::Plain, Icon::Block, "Remove this block") {
                out.push(Action::RemoveAddress(hash));
            }
        }
        (Kind::BlockedMe, Some(id), _) => {
            if page.monitored && item(ui, ItemKind::Plain, Icon::Clock, "Temporary block") {
                out.push(Action::TempBlock(id, name.clone()));
            }
            // A running monitor keeps its own marks: it clears them all at
            // once ("Clear all"), not one by one.
            if !page.monitored && item(ui, ItemKind::Plain, Icon::Close, "Forget this mark") {
                out.push(Action::ForgetBlockedMe(id, name));
            }
        }
        _ => {}
    }
}

/// A line of a menu that only says something.
fn muted_item(ui: &mut Ui, text: &str) {
    ui.add_space(theme::GAP_XS);
    ui.horizontal(|ui| {
        ui.add_space(theme::GAP_S);
        ui.label(
            RichText::new(text)
                .size(theme::SIZE_SMALL)
                .color(theme::MUTED),
        );
    });
    ui.add_space(theme::GAP_XS);
}

/// "2:41" for the seconds until the game's next refresh.
pub(super) fn clock(secs: f32) -> String {
    let s = secs.max(0.0).round() as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

/// The search field, the chips and the game's count.
fn tools(ui: &mut Ui, state: &mut State, page: &Page<'_>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::splat(theme::GAP_S);
        parts::field(
            ui,
            &mut state.search,
            "Search names",
            Some(Icon::Search),
            SEARCH_W.min(ui.available_width()),
        );
        if parts::filter_chip(ui, state.filter.is_none(), "All").clicked() {
            state.filter = None;
        }
        for (kind, n) in Kind::ALL.into_iter().zip(state.counts) {
            let label = match n {
                0 => kind.label().to_owned(),
                n => format!("{} · {n}", kind.label()),
            };
            if parts::filter_chip(ui, state.filter == Some(kind), &label).clicked() {
                state.filter = Some(kind);
            }
        }
        let Some((count, refresh)) = page.game else {
            return;
        };
        let mut text = format!("In the game: {count} of {GAME_LIST_MAX}");
        if let Some(s) = refresh {
            text.push_str(&format!(" · refreshes in {}", clock(s)));
        }
        let label = parts::row_end(ui, &text);
        parts::tooltip(
            label,
            "The game keeps its own copy of your Steam block list and reads it again every \
             5 minutes.",
        );
    });
}

/// Draw the page. Returns what the user asked for.
pub fn show(ui: &mut Ui, state: &mut State, page: &Page<'_>) -> Vec<Action> {
    let mut out = Vec::new();
    if let Some(why) = page.no_history {
        shell::empty(ui, Icon::Block, "The player history is not available", why);
        return out;
    }
    if state.counted_for != Some(page.version) {
        state.counts = Kind::ALL.map(|kind| page.rows.iter().filter(|r| r.kind == kind).count());
        state.on_steam = page.rows.iter().filter(|r| r.on_steam).count();
        state.counted_for = Some(page.version);
    }
    // The reminder: temporary blocks are meant to be taken off Steam again.
    let on_steam = state.on_steam;
    if on_steam > 0 {
        // Short enough for the narrowest window; each row's menu opens the
        // profile to unblock on.
        let text = if on_steam == 1 {
            "1 temporary block is still on Steam".to_owned()
        } else {
            format!("{on_steam} temporary blocks are still on Steam")
        };
        let action = Some("Open Steam's blocked list");
        if parts::strip(ui, Tone::Warn, Icon::Clock, &text, action) {
            out.push(Action::OpenBlockedPage);
        }
        ui.add_space(theme::GAP_M);
    }
    tools(ui, state, page);
    ui.add_space(theme::GAP_M);

    let asked = (page.version, state.search.clone(), state.filter);
    if state.shown_for.as_ref() != Some(&asked) {
        state.shown = shown(page.rows, &state.search, state.filter);
        state.shown_for = Some(asked);
    }
    let shown: Vec<&Row> = state
        .shown
        .iter()
        .filter_map(|i| page.rows.get(*i))
        .collect();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if state.filter == Some(Kind::BlockedMe) && !shown.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::GAP_M;
                    ui.label(
                        RichText::new(
                            "Sessions with these players kept ending at once, as they do when \
                             a player has blocked you.",
                        )
                        .size(theme::SIZE_SMALL + 1.0)
                        .color(theme::MUTED),
                    );
                    if parts::button(ui, ButtonKind::Plain, None, "Clear all").clicked() {
                        out.push(Action::ClearBlockedMe);
                    }
                });
                ui.add_space(theme::GAP_S);
            }
            if shown.is_empty() {
                ui.add_space(theme::GAP_L);
                let text = match (page.rows.is_empty(), state.filter) {
                    (true, _) => "Nothing is blocked.",
                    (false, Some(Kind::BlockedMe)) => "No player seems to have blocked you.",
                    (false, _) => "No block matches.",
                };
                ui.label(RichText::new(text).color(theme::MUTED));
            } else {
                let look = TableLook {
                    selected: page
                        .selected
                        .and_then(|id| shown.iter().position(|r| r.id == Some(id))),
                    keys: true,
                    ..TableLook::default()
                };
                // A narrow window drops "Last met": the name and the note
                // need the room more.
                let kept: Vec<usize> = (0..COLUMNS.len())
                    .filter(|c| *c != LAST_MET || ui.available_width() >= WIDE)
                    .collect();
                let columns: Vec<Column> = kept.iter().map(|c| COLUMNS[*c]).collect();
                // A right-click on a row opens the menu its "…" button has.
                let mut chosen = Vec::new();
                let cells = |ui: &mut Ui, i: usize, col: usize| {
                    let row = shown[i];
                    match kept[col] {
                        0 => {
                            let ink = if row.id.is_some() {
                                theme::TEXT
                            } else {
                                theme::MUTED
                            };
                            let blank = people::is_blank_name(&row.name);
                            let ink = if blank { theme::MUTED } else { ink };
                            cell_text(ui, &people::shown_name(&row.name), ink);
                        }
                        1 => {
                            if row.kind == Kind::Temporary {
                                parts::chip(ui, Tone::Warn, row.kind.label());
                            } else {
                                cell_text(ui, row.kind.label(), theme::TEXT);
                            }
                        }
                        2 => {
                            let ink = if row.note_muted {
                                theme::MUTED
                            } else {
                                theme::TEXT
                            };
                            cell_text(ui, &row.note, ink);
                        }
                        3 => cell_text(ui, &row.last_met, theme::TEXT),
                        4 => {
                            let ink = match row.in_game_tone {
                                Tone::Warn => theme::WARN,
                                Tone::Bad => theme::BAD,
                                Tone::Neutral if row.in_game == "active" => theme::TEXT,
                                Tone::Neutral => theme::MUTED,
                            };
                            cell_text(ui, &row.in_game, ink);
                        }
                        _ => {
                            let label = format!("Actions for {}", people::cut_name(&row.name));
                            let dots = parts::icon_button(ui, Icon::Dots, &label);
                            parts::menu(&dots, |ui| row_menu(ui, row, page, &mut out));
                        }
                    }
                };
                let clicked = parts::table_menu(
                    ui,
                    "blocks",
                    &columns,
                    shown.len(),
                    &look,
                    cells,
                    |ui, i| {
                        row_menu(ui, shown[i], page, &mut chosen);
                    },
                );
                out.append(&mut chosen);
                if let Some(id) = clicked.row.and_then(|i| shown[i].id) {
                    out.push(Action::Details(id.0, Some(detail::Tab::History), None));
                } else if let Some(id) = clicked.moved.and_then(|i| shown[i].id)
                    && page.selected.is_some()
                {
                    // An open panel follows the keys.
                    out.push(Action::Details(id.0, Some(detail::Tab::History), None));
                }
            }
            if !page.steam_read {
                ui.add_space(theme::GAP_M);
                ui.label(
                    RichText::new(
                        "The accounts you blocked on Steam are listed while the game is running.",
                    )
                    .size(theme::SIZE_SMALL + 1.0)
                    .color(theme::MUTED),
                );
            }
            ui.add_space(theme::GAP_M);
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockedme::Mark;
    use crate::gui::people::AddressBlock;
    use crate::history::{Block, Known};

    const MIN: i128 = 60 * 1_000_000_000;
    const DAY: i128 = 24 * 60 * MIN;
    const NOW: i128 = 20_000 * DAY;

    fn known(id: u64, name: &str, met: i64, last: i128) -> Known {
        Known {
            steam_id: SteamId(id),
            steam_name: Some(name.to_owned()),
            char_name: None,
            times_met: met,
            last_seen_ns: last,
            note: None,
            tags: Vec::new(),
            linked: false,
            linked_to: Vec::new(),
            invalid_stats: None,
        }
    }

    fn who(id: u64, name: Option<&str>) -> Who {
        Who {
            steam_id: SteamId(id),
            name: name.map(str::to_owned),
        }
    }

    fn lists() -> Lists {
        let mut players = vec![
            known(1, "Pale Lantern", 2, NOW),
            known(2, "thornwick", 1, NOW - 2 * DAY),
            known(3, "Grey Abbot", 5, NOW - 21 * DAY),
            known(4, "Grey Abbot II", 1, NOW - 21 * DAY),
        ];
        players[2].note = Some("ganker".into());
        let mut lists = Lists::default();
        lists.players = players;
        lists.blocks = vec![Block {
            steam_id: SteamId(1),
            note: "macro user".into(),
            added_ns: NOW,
        }];
        lists.addresses = vec![AddressBlock {
            hash: [9; 16],
            note: String::new(),
            added_ns: NOW,
            carriers: vec![SteamId(1)],
        }];
        lists.linked = vec![(SteamId(4), SteamId(1), false)];
        lists.temporary = vec![(SteamId(2), Stage::OnSteam, NOW - 14 * MIN, String::new())];
        lists.blocked_me = vec![(
            SteamId(7),
            Mark {
                attempts: 2,
                first_ns: NOW - DAY,
                last_ns: NOW,
            },
        )];
        lists.indexed()
    }

    fn find(rows: &[Row], kind: Kind) -> Vec<&Row> {
        rows.iter().filter(|r| r.kind == kind).collect()
    }

    #[test]
    fn every_kind_of_block_gets_its_row() {
        let lists = lists();
        let steam = [who(2, None), who(3, None), who(8, Some("Nettle"))];
        let in_game: HashSet<SteamId> = [SteamId(3)].into();
        let rows = rows(&Sources {
            lists: &lists,
            steam: Some(&steam),
            game_blocked: Some(&in_game),
            live_temporary: &[],
            run_marks: &[],
            now_ns: NOW,
        });
        let kinds: Vec<Kind> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Temporary,
                Kind::Ds3sm,
                Kind::Steam,
                Kind::Steam,
                Kind::Linked,
                Kind::Address,
                Kind::BlockedMe
            ]
        );

        let temp = find(&rows, Kind::Temporary)[0];
        assert_eq!((temp.name.as_str(), temp.on_steam), ("thornwick", true));
        assert_eq!(temp.note, "blocked 14 min ago");
        assert_eq!(temp.in_game, "pending, up to 5 min");
        assert_eq!(temp.last_met, "2 days ago");

        let own = find(&rows, Kind::Ds3sm)[0];
        assert_eq!(
            (own.note.as_str(), own.in_game.as_str()),
            ("macro user", "by ds3sm")
        );

        // The temporary block is not listed a second time as a Steam block.
        let steam_rows = find(&rows, Kind::Steam);
        assert_eq!(steam_rows[0].name, "Grey Abbot");
        assert_eq!(
            (steam_rows[0].note.as_str(), steam_rows[0].in_game.as_str()),
            ("ganker", "active")
        );
        assert_eq!(
            steam_rows[1].name, "Nettle",
            "Steam's name for a player never met"
        );
        assert!(steam_rows[1].note_muted);
        assert_eq!(steam_rows[1].in_game_tone, Tone::Warn);
        assert_eq!(steam_rows[1].last_met, "never");

        assert_eq!(find(&rows, Kind::Linked)[0].note, "linked to Pale Lantern");
        let address = find(&rows, Kind::Address)[0];
        assert_eq!(address.id, None);
        assert_eq!(address.note, "recorded for Pale Lantern");
        let me = find(&rows, Kind::BlockedMe)[0];
        assert_eq!(me.note, "2 short attempts, last today");
        assert_eq!(me.in_game, "not blocked");
        assert_eq!(me.name, "7", "an account with no name is listed by its ID");
    }

    #[test]
    fn without_the_game_the_steam_list_is_absent_and_the_time_rule_speaks() {
        let lists = lists();
        let live = [TempBlockView {
            who: who(2, Some("thornwick")),
            state: Stage::Active,
            since_ns: NOW - 6 * MIN,
        }];
        let rows = rows(&Sources {
            lists: &lists,
            steam: None,
            game_blocked: None,
            live_temporary: &live,
            run_marks: &[],
            now_ns: NOW,
        });
        assert!(find(&rows, Kind::Steam).is_empty());
        // The monitor's newer state replaces the file's.
        let temp = find(&rows, Kind::Temporary)[0];
        assert_eq!(
            (temp.in_game.as_str(), temp.note.as_str()),
            ("active", "blocked 6 min ago")
        );
    }

    #[test]
    fn this_runs_marks_join_the_kept_ones_marked_as_such() {
        let lists = lists();
        let mark = |attempts, last_ns| Mark {
            attempts,
            first_ns: last_ns - MIN,
            last_ns,
        };
        let run = [
            // Kept already (the history lists it): not a second time.
            (who(7, Some("Seven")), mark(3, NOW)),
            (who(9, Some("Low Tide Sam")), mark(2, NOW - 3 * MIN)),
            // Blocked on ds3sm's list as well.
            (who(1, None), mark(4, NOW - 40 * 1_000_000_000)),
        ];
        let rows = rows(&Sources {
            lists: &lists,
            steam: None,
            game_blocked: None,
            live_temporary: &[],
            run_marks: &run,
            now_ns: NOW,
        });
        let me = find(&rows, Kind::BlockedMe);
        let seen: Vec<(&str, &str, &str)> = me
            .iter()
            .map(|r| (r.name.as_str(), r.note.as_str(), r.in_game.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "Low Tide Sam",
                    "2 short attempts, last 3 min ago (this run only)",
                    "not blocked"
                ),
                (
                    "Pale Lantern",
                    "4 short attempts, last 40 s ago (this run only)",
                    "blocked"
                ),
                // The kept mark, named by the monitor.
                ("Seven", "2 short attempts, last today", "not blocked"),
            ]
        );
    }

    #[test]
    fn a_temporary_block_is_not_read_while_the_games_list_is_not() {
        let lists = lists();
        let rows = rows(&Sources {
            lists: &lists,
            steam: Some(&[]),
            game_blocked: None,
            live_temporary: &[],
            run_marks: &[],
            now_ns: NOW,
        });
        let temp = find(&rows, Kind::Temporary)[0];
        assert_eq!(
            (temp.in_game.as_str(), temp.in_game_tone),
            ("not read", Tone::Neutral)
        );
    }

    #[test]
    fn names_in_notes_are_cleaned() {
        let mut lists = lists();
        lists.players[0].steam_name = Some("Pale\nLantern\u{202E}".into());
        let lists = lists.indexed();
        let rows = rows(&Sources {
            lists: &lists,
            steam: None,
            game_blocked: None,
            live_temporary: &[],
            run_marks: &[],
            now_ns: NOW,
        });
        assert_eq!(find(&rows, Kind::Linked)[0].note, "linked to Pale Lantern");
        assert_eq!(
            find(&rows, Kind::Address)[0].note,
            "recorded for Pale Lantern"
        );
    }

    #[test]
    fn the_search_and_the_filter_pick_rows() {
        let lists = lists();
        let rows = rows(&Sources {
            lists: &lists,
            steam: None,
            game_blocked: None,
            live_temporary: &[],
            run_marks: &[],
            now_ns: NOW,
        });
        let names = |picked: Vec<usize>| -> Vec<String> {
            picked.into_iter().map(|i| rows[i].name.clone()).collect()
        };
        assert_eq!(shown(&rows, "", None).len(), rows.len());
        assert_eq!(names(shown(&rows, " PALE ", None)), ["Pale Lantern"]);
        assert_eq!(
            names(shown(&rows, "pale", Some(Kind::Ds3sm))),
            ["Pale Lantern"]
        );
        assert!(shown(&rows, "nobody", None).is_empty());
    }

    #[test]
    fn short_times_read_in_seconds_minutes_and_hours() {
        assert_eq!(since(NOW - 40 * 1_000_000_000, NOW), "40 s ago");
        assert_eq!(since(NOW - 14 * MIN, NOW), "14 min ago");
        assert_eq!(since(NOW - 3 * 60 * MIN, NOW), "3 h ago");
        assert_eq!(since(NOW - 2 * DAY, NOW), "2 days ago");
        assert_eq!(clock(161.0), "2:41");
        assert_eq!(clock(-3.0), "0:00");
    }
}
