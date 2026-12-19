//! The Players page: everyone the player history knows, in one table.
//!
//! Search, filter chips (the game's Recently Played With list, the tags in
//! use, linked accounts) and sorting by a column's title. Selecting a row
//! opens the Details panel on History, where the note, the tags and the
//! block are changed. The column titles stay at the top while the list
//! scrolls; the Up and Down keys (Page Up, Page Down, Home, End) move along
//! the rows, Enter opens a row's Details, and an open panel follows the
//! keys. Under the "Linked" chip the page also lists the pairs of accounts
//! that may be one person, each account with what tells it apart, to link
//! or to dismiss.
//!
//! [`shown`] decides which players are listed and in what order; it draws
//! nothing and is tested. The page keeps its answer until the list, the
//! search, the filter or the sorting changes, so a long history is gone
//! through once per change, not once per frame.

use super::detail::{self, Action};
use super::icons::{self, Icon};
use super::parts::{self, Column, ItemKind, TableLook, Tone, Width};
use super::people::{self, shown_name};
use super::shell;
use super::theme;
use crate::history::{Known, LinkEvidence, Suggestion};
use crate::model::SteamId;
use eframe::egui::{self, RichText, Ui, Vec2};
use std::collections::{HashMap, HashSet};

/// Width of the search field.
pub const SEARCH_W: f32 = 220.0;
/// How many tags get a filter chip: the most used.
const TAG_CHIPS: usize = 4;

/// Which players the table lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    /// In the game's Recently Played With list.
    Recent,
    /// Carrying this tag.
    Tag(String),
    /// Linked to another account as the same person.
    Linked,
}

/// What the table is sorted by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortBy {
    Name,
    Character,
    LastMet,
    TimesMet,
}

/// The columns, and what each sorts by (the tags don't sort). The last,
/// empty one keeps the right-aligned counts clear of the scroll bar, as the
/// Blocks table's menu column does.
const COLUMNS: [Column; 6] = [
    Column {
        title: "Steam name",
        width: Width::Fill(1.3),
        right: false,
    },
    Column {
        title: "Last character",
        width: Width::Fill(1.1),
        right: false,
    },
    Column {
        title: "Tags",
        width: Width::Fill(1.0),
        right: false,
    },
    Column {
        title: "Last met",
        width: Width::Fixed(112.0),
        right: false,
    },
    Column {
        title: "Times met",
        width: Width::Fixed(72.0),
        right: true,
    },
    Column {
        title: "",
        width: Width::Fixed(0.0),
        right: false,
    },
];
const SORTS: [(usize, SortBy); 4] = [
    (0, SortBy::Name),
    (1, SortBy::Character),
    (3, SortBy::LastMet),
    (4, SortBy::TimesMet),
];
const SORTABLE: [usize; 4] = [0, 1, 3, 4];

/// What the answer of [`shown`] was worked out for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asked {
    version: u64,
    search: String,
    filter: Filter,
    sort: (SortBy, bool),
    /// The accounts on the game's Recently Played With list, sorted.
    recent: Vec<SteamId>,
}

/// The "Recently played with" set as a cache key: its accounts in order.
fn recent_key(recent: &HashSet<SteamId>) -> Vec<SteamId> {
    let mut ids: Vec<SteamId> = recent.iter().copied().collect();
    ids.sort_unstable();
    ids
}

/// What the user chose on the page.
pub struct State {
    search: String,
    filter: Filter,
    /// The column sorted by, and whether largest (or latest) comes first.
    sort: (SortBy, bool),
    shown: Vec<usize>,
    shown_for: Option<Asked>,
    /// The tags with a chip ([`top_tags`]) and where each account stands
    /// in the list, worked out once per version of the list.
    tags: Vec<String>,
    index: HashMap<SteamId, usize>,
    list_for: Option<u64>,
}

impl Default for State {
    fn default() -> Self {
        State {
            search: String::new(),
            filter: Filter::All,
            sort: (SortBy::LastMet, true),
            shown: Vec::new(),
            shown_for: None,
            tags: Vec::new(),
            index: HashMap::new(),
            list_for: None,
        }
    }
}

/// The players of the list by Steam ID.
#[derive(Clone, Copy)]
struct Lookup<'a> {
    players: &'a [Known],
    index: &'a HashMap<SteamId, usize>,
}

impl<'a> Lookup<'a> {
    fn get(self, id: &SteamId) -> Option<&'a Known> {
        self.index.get(id).and_then(|&i| self.players.get(i))
    }
}

/// What the page shows.
pub struct Page<'a> {
    pub players: &'a [Known],
    /// Changes when `players` does.
    pub version: u64,
    pub suggestions: &'a [Suggestion],
    /// The game's Recently Played With list (`None`: not read).
    pub recent: Option<&'a HashSet<SteamId>>,
    /// The accounts on ds3sm's block list.
    pub blocked: &'a HashSet<SteamId>,
    /// The player the Details panel is open for.
    pub selected: Option<SteamId>,
    /// Why there is no player history, when there is none.
    pub no_history: Option<&'a str>,
}

/// The name a player is listed under: the Steam name, or the ID until one
/// was seen.
pub fn name_of(p: &Known) -> String {
    p.steam_name
        .clone()
        .unwrap_or_else(|| p.steam_id.to_string())
}

/// A row's menu, opened by a right-click: what the Session page's row
/// menu offers, for a player who need not be in the session.
fn row_menu(ui: &mut Ui, p: &Known, page: &Page<'_>, out: &mut Vec<Action>) {
    let item = |ui: &mut Ui, kind, icon, label: &str| {
        parts::menu_item(ui, kind, Some(icon), label).clicked()
    };
    let id = p.steam_id;
    let history = Some(detail::Tab::History);
    if item(ui, ItemKind::Plain, Icon::User, "Open Steam profile") {
        out.push(Action::OpenProfile(id));
    }
    if item(ui, ItemKind::Plain, Icon::Copy, "Copy Steam ID") {
        out.push(Action::CopyId(id));
    }
    if item(ui, ItemKind::Plain, Icon::Note, "Edit note") {
        out.push(Action::Details(id.0, history, Some(detail::Focus::Note)));
    }
    if item(ui, ItemKind::Plain, Icon::Tag, "Tags") {
        out.push(Action::Details(id.0, history, Some(detail::Focus::Tag)));
    }
    if item(ui, ItemKind::Plain, Icon::Panel, "Details") {
        out.push(Action::Details(id.0, history, None));
    }
    parts::menu_separator(ui);
    // As messages name them: cleaned and cut (`people::cut_name`).
    let name = people::cut_name(&name_of(p));
    if page.blocked.contains(&id) {
        if item(ui, ItemKind::Plain, Icon::Block, "Unblock") {
            out.push(Action::Unblock(id, name.clone()));
        }
    } else if item(ui, ItemKind::Danger, Icon::Block, "Block") {
        out.push(Action::Block(id, name.clone()));
    }
    if item(ui, ItemKind::Plain, Icon::Clock, "Temporary block") {
        out.push(Action::TempBlock(id, name));
    }
}

/// What a column sorts by, for one player.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Text(String),
    Number(i128),
}

/// The players to list, as indexes into `players`, in order: those the
/// filter keeps and the search finds (in a name, the note, a tag or the
/// Steam ID; letter case ignored), sorted by `sort`.
pub fn shown(
    players: &[Known],
    search: &str,
    filter: &Filter,
    sort: (SortBy, bool),
    recent: &HashSet<SteamId>,
) -> Vec<usize> {
    let needle = search.trim().to_lowercase();
    let has = |text: &str| text.to_lowercase().contains(&needle);
    let found = |p: &Known| {
        needle.is_empty()
            || p.steam_name.as_deref().is_some_and(has)
            || p.char_name.as_deref().is_some_and(has)
            || p.note.as_deref().is_some_and(has)
            || p.tags.iter().any(|t| has(t))
            || p.steam_id.to_string().contains(&needle)
    };
    let kept = |p: &Known| match filter {
        Filter::All => true,
        Filter::Recent => recent.contains(&p.steam_id),
        Filter::Tag(tag) => p.tags.contains(tag),
        Filter::Linked => p.linked,
    };
    let key = |p: &Known| match sort.0 {
        SortBy::Name => Key::Text(name_of(p).to_lowercase()),
        SortBy::Character => Key::Text(p.char_name.clone().unwrap_or_default().to_lowercase()),
        SortBy::LastMet => Key::Number(p.last_seen_ns),
        SortBy::TimesMet => Key::Number(i128::from(p.times_met)),
    };
    let mut keyed: Vec<(Key, usize)> = players
        .iter()
        .enumerate()
        .filter(|(_, p)| kept(p) && found(p))
        .map(|(i, p)| (key(p), i))
        .collect();
    keyed.sort_by(|(a, i), (b, j)| {
        let order = if sort.1 { b.cmp(a) } else { a.cmp(b) };
        // Equal players keep the list's own order (most recently met first).
        order.then(i.cmp(j))
    });
    keyed.into_iter().map(|(_, i)| i).collect()
}

/// The `n` tags carried by the most players, most used first.
pub fn top_tags(players: &[Known], n: usize) -> Vec<String> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for tag in players.iter().flat_map(|p| &p.tags) {
        *count.entry(tag.as_str()).or_default() += 1;
    }
    let mut tags: Vec<(&str, usize)> = count.into_iter().collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    tags.into_iter()
        .take(n)
        .map(|(t, _)| t.to_owned())
        .collect()
}

/// Why two accounts may be one person, in words.
fn evidence(s: &Suggestion) -> String {
    let parts: Vec<String> = s
        .evidence
        .iter()
        .map(|e| match e {
            LinkEvidence::SameAddress(_) => "played from the same connection".to_owned(),
            LinkEvidence::SameSteamName(n) => {
                format!("used the same Steam name, “{}”", shown_name(n))
            }
        })
        .collect();
    let line = parts.join(" and ");
    let mut first = line.chars();
    match first.next() {
        Some(c) => format!("Both {c}{}.", first.as_str()),
        None => String::new(),
    }
}

/// What tells an account of a suggestion apart, after its name: the short
/// Steam ID, the last character, and the meetings.
fn account_facts(id: SteamId, known: Option<&Known>) -> String {
    let mut parts = vec![detail::short_id(id)];
    if let Some(c) = known.and_then(|p| p.char_name.as_deref()) {
        parts.push(shown_name(c).into_owned());
    }
    parts.push(match known {
        Some(p) if p.times_met == 1 => format!("met once, {}", people::ago_now(p.last_seen_ns)),
        Some(p) if p.times_met > 1 => format!(
            "met {} times, last {}",
            p.times_met,
            people::ago_now(p.last_seen_ns)
        ),
        _ => "never met".to_owned(),
    });
    parts.join(" · ")
}

/// The name a suggestion or a message calls an account by: its shown name,
/// cut to [`people::NAME_MAX`]; with the short Steam ID when `twin` (the
/// other account goes by the same name).
fn called(id: SteamId, known: Option<&Known>, twin: bool) -> String {
    let name = known.map_or_else(|| id.to_string(), name_of);
    let name = people::cut_name(&name);
    if twin {
        format!("{name} ({})", detail::short_id(id))
    } else {
        name
    }
}

fn cell_text(ui: &mut Ui, text: &str, muted: bool) {
    let ink = if muted { theme::MUTED } else { theme::TEXT };
    ui.add(egui::Label::new(RichText::new(text).color(ink)).truncate());
}

/// A name in a cell: as [`shown_name`] shows it, muted when it is a
/// placeholder (no name, or only the ID).
fn name_cell(ui: &mut Ui, name: Option<&str>, or_else: &str) {
    match name {
        Some(n) => {
            let shown = shown_name(n);
            cell_text(ui, &shown, people::is_blank_name(n));
        }
        None => cell_text(ui, or_else, true),
    }
}

/// The search field, the filter chips and the count.
fn tools(ui: &mut Ui, state: &mut State, page: &Page<'_>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::splat(theme::GAP_S);
        parts::field(
            ui,
            &mut state.search,
            "Search names, notes",
            Some(Icon::Search),
            SEARCH_W.min(ui.available_width()),
        );
        let mut chips: Vec<(String, Filter)> = vec![("All".to_owned(), Filter::All)];
        if page.recent.is_some() {
            chips.push(("Recently played with".to_owned(), Filter::Recent));
        }
        for tag in &state.tags {
            chips.push((tag.clone(), Filter::Tag(tag.clone())));
        }
        // A tag chosen elsewhere keeps its chip while it filters.
        if let Filter::Tag(tag) = &state.filter
            && !chips.iter().any(|(_, f)| f == &state.filter)
        {
            chips.push((tag.clone(), state.filter.clone()));
        }
        let linked = match page.suggestions.len() {
            0 => "Linked".to_owned(),
            n => format!("Linked · {n} to confirm"),
        };
        chips.push((linked, Filter::Linked));
        for (label, filter) in chips {
            if parts::filter_chip(ui, state.filter == filter, &label).clicked() {
                state.filter = filter;
            }
        }
        let count = match (state.shown.len(), page.players.len()) {
            (shown, all) if shown == all => format!("{all} players"),
            (shown, all) => format!("{shown} of {all} players"),
        };
        parts::row_end(ui, &count);
    });
}

/// One account of a suggestion: its name (opens its Details), what tells
/// it apart, its Steam profile, and the accounts it is linked to already.
fn suggested_account(
    ui: &mut Ui,
    id: SteamId,
    twin: bool,
    known: Lookup<'_>,
    out: &mut Vec<Action>,
) {
    let me = known.get(&id);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_S, theme::GAP_XS);
        let name = called(id, me, false);
        let open = parts::link(ui, &name);
        if open.clicked() {
            out.push(Action::Details(id.0, Some(detail::Tab::History), None));
        }
        parts::tooltip(open, "Open the Details");
        ui.label(
            RichText::new(account_facts(id, me))
                .size(theme::SIZE_SMALL)
                .color(theme::MUTED),
        );
        if parts::link(ui, "Steam profile").clicked() {
            out.push(Action::OpenProfile(id));
        }
    });
    let linked = me.map_or(&[][..], |p| p.linked_to.as_slice());
    if !linked.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_S, theme::GAP_XS);
            ui.add_space(theme::GAP_M);
            ui.label(
                RichText::new("Already linked to")
                    .size(theme::SIZE_SMALL)
                    .color(theme::MUTED),
            );
            for other in linked {
                let them = known.get(other);
                if parts::link(ui, &called(*other, them, twin)).clicked() {
                    out.push(Action::Details(other.0, Some(detail::Tab::History), None));
                }
            }
        });
    }
}

/// The pairs that may be one person, each with its two accounts and its
/// two answers.
fn suggestions(ui: &mut Ui, page: &Page<'_>, known: Lookup<'_>, out: &mut Vec<Action>) {
    parts::card(ui, |ui| {
        ui.label(
            RichText::new("May be the same person")
                .size(theme::SIZE_SMALL)
                .color(theme::MUTED),
        );
        for (n, s) in page.suggestions.iter().enumerate() {
            ui.add_space(if n == 0 { theme::GAP_XS } else { theme::GAP_M });
            ui.add(egui::Label::new(evidence(s)).wrap());
            ui.add_space(theme::GAP_XS);
            let (ka, kb) = (known.get(&s.a), known.get(&s.b));
            // The same name twice tells nothing apart: the IDs do.
            let twin = called(s.a, ka, false) == called(s.b, kb, false);
            suggested_account(ui, s.a, twin, known, out);
            suggested_account(ui, s.b, twin, known, out);
            ui.add_space(theme::GAP_XS);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_M, theme::GAP_XS);
                let both = format!("{} and {}", called(s.a, ka, twin), called(s.b, kb, twin));
                if parts::link(ui, "Link them").clicked() {
                    out.push(Action::Link(s.a, s.b, both));
                }
                if parts::link(ui, "Not the same person").clicked() {
                    out.push(Action::DismissLink(s.a, s.b));
                }
            });
        }
        ui.add_space(theme::GAP_M);
        ui.label(
            RichText::new("A block on one linked account covers the others.")
                .size(theme::SIZE_SMALL)
                .color(theme::MUTED),
        );
    });
    ui.add_space(theme::GAP_M);
}

/// Draw the page. Returns what the user asked for.
pub fn show(ui: &mut Ui, state: &mut State, page: &Page<'_>) -> Vec<Action> {
    let mut out = Vec::new();
    if let Some(why) = page.no_history {
        shell::empty(ui, Icon::User, "The player history is not available", why);
        return out;
    }
    if page.players.is_empty() {
        shell::empty(
            ui,
            Icon::User,
            "No players yet",
            "Everyone you meet in a session is listed here.",
        );
        return out;
    }
    if state.filter == Filter::Recent && page.recent.is_none() {
        state.filter = Filter::All;
    }
    let none = HashSet::new();
    let recent = page.recent.unwrap_or(&none);
    let asked = Asked {
        version: page.version,
        search: state.search.clone(),
        filter: state.filter.clone(),
        sort: state.sort,
        recent: recent_key(recent),
    };
    if state.shown_for.as_ref() != Some(&asked) {
        state.shown = shown(
            page.players,
            &state.search,
            &state.filter,
            state.sort,
            recent,
        );
        state.shown_for = Some(asked);
    }
    if state.list_for != Some(page.version) {
        state.tags = top_tags(page.players, TAG_CHIPS);
        state.index = page
            .players
            .iter()
            .enumerate()
            .map(|(i, p)| (p.steam_id, i))
            .collect();
        state.list_for = Some(page.version);
    }

    tools(ui, state, page);
    ui.add_space(theme::GAP_M);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if state.filter == Filter::Linked && !page.suggestions.is_empty() {
                let known = Lookup {
                    players: page.players,
                    index: &state.index,
                };
                suggestions(ui, page, known, &mut out);
            }
            if state.shown.is_empty() {
                ui.add_space(theme::GAP_L);
                let text = match state.filter {
                    Filter::Linked => "No accounts are linked.",
                    _ => "No player matches.",
                };
                ui.label(RichText::new(text).color(theme::MUTED));
                return;
            }
            let sort_column = SORTS
                .iter()
                .find(|(_, by)| *by == state.sort.0)
                .map(|(col, _)| (*col, state.sort.1));
            let look = TableLook {
                sortable: &SORTABLE,
                sort: sort_column,
                selected: page.selected.and_then(|id| {
                    state
                        .shown
                        .iter()
                        .position(|i| page.players[*i].steam_id == id)
                }),
                keys: true,
            };
            let rows = &state.shown;
            let mut chosen = Vec::new();
            let clicked = parts::table_menu(
                ui,
                "players",
                &COLUMNS,
                rows.len(),
                &look,
                |ui, row, col| {
                    let p = &page.players[rows[row]];
                    match col {
                        0 => {
                            ui.spacing_mut().item_spacing.x = theme::GAP_XS + 2.0;
                            name_cell(ui, p.steam_name.as_deref(), &p.steam_id.to_string());
                            if page.blocked.contains(&p.steam_id) {
                                let mark = icons::show(ui, Icon::Block, 14.0, theme::BAD);
                                parts::tooltip(mark, "On your block list");
                            }
                        }
                        1 => name_cell(ui, p.char_name.as_deref(), ""),
                        2 => {
                            ui.spacing_mut().item_spacing.x = theme::GAP_XS;
                            // The stat check's own mark, before the
                            // user's tags.
                            if let Some((n, last)) = p.invalid_stats {
                                let mark = parts::chip(ui, Tone::Warn, "invalid stats");
                                parts::tooltip(
                                    mark,
                                    &format!(
                                        "Their attributes could not be real in {n} session{}, last {}. Details has the numbers.",
                                        if n == 1 { "" } else { "s" },
                                        people::ago_now(last)
                                    ),
                                );
                            }
                            for tag in &p.tags {
                                parts::chip(ui, Tone::Neutral, tag);
                            }
                        }
                        3 => {
                            let when = if p.times_met == 0 {
                                "never".to_owned()
                            } else {
                                people::ago_now(p.last_seen_ns)
                            };
                            cell_text(ui, &when, p.times_met == 0);
                        }
                        5 => {}
                        _ => {
                            parts::number(
                                ui,
                                &p.times_met.to_string(),
                                theme::number(theme::SIZE_BODY),
                                theme::TEXT,
                            );
                        }
                    }
                },
                |ui, row| row_menu(ui, &page.players[rows[row]], page, &mut chosen),
            );
            out.append(&mut chosen);
            if let Some(col) = clicked.title
                && let Some((_, by)) = SORTS.iter().find(|(c, _)| *c == col)
            {
                state.sort = if state.sort.0 == *by {
                    (*by, !state.sort.1)
                } else {
                    // Names start at A; times and counts at the top.
                    (*by, matches!(by, SortBy::LastMet | SortBy::TimesMet))
                };
            }
            if let Some(row) = clicked.row {
                let id = page.players[rows[row]].steam_id;
                out.push(Action::Details(id.0, Some(detail::Tab::History), None));
            } else if let Some(row) = clicked.moved
                && page.selected.is_some()
            {
                // An open panel follows the keys.
                let id = page.players[rows[row]].steam_id;
                out.push(Action::Details(id.0, Some(detail::Tab::History), None));
            }
            ui.add_space(theme::GAP_M);
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(id: u64, steam: &str, character: &str, met: i64, last: i128) -> Known {
        Known {
            steam_id: SteamId(id),
            steam_name: (!steam.is_empty()).then(|| steam.to_owned()),
            char_name: (!character.is_empty()).then(|| character.to_owned()),
            times_met: met,
            last_seen_ns: last,
            note: None,
            tags: Vec::new(),
            linked: false,
            linked_to: Vec::new(),
            invalid_stats: None,
        }
    }

    fn list() -> Vec<Known> {
        let mut v = vec![
            known(1, "Moth Vicar", "Wren", 4, 400),
            known(2, "ashen kestrel", "Sir Aldric", 3, 300),
            known(3, "Pale Lantern", "Ysolde", 2, 200),
            known(4, "", "", 0, 0),
        ];
        v[0].tags = vec!["laggy".into()];
        v[1].note = Some("Bows first".into());
        v[2].tags = vec!["cheater".into(), "laggy".into()];
        v[2].linked = true;
        v
    }

    fn ids(players: &[Known], shown: &[usize]) -> Vec<u64> {
        shown.iter().map(|i| players[*i].steam_id.0).collect()
    }

    #[test]
    fn search_looks_in_names_notes_tags_and_ids_whatever_the_case() {
        let p = list();
        let none = HashSet::new();
        let by = (SortBy::LastMet, true);
        let find = |text: &str| ids(&p, &shown(&p, text, &Filter::All, by, &none));
        assert_eq!(find(""), [1, 2, 3, 4]);
        assert_eq!(find("  KESTREL "), [2]);
        assert_eq!(find("aldric"), [2]);
        assert_eq!(find("bows"), [2]);
        assert_eq!(find("lag"), [1, 3]);
        assert_eq!(find("4"), [4]);
        assert!(find("nobody").is_empty());
    }

    #[test]
    fn a_new_player_on_the_recent_list_is_a_new_key() {
        let a: HashSet<SteamId> = [SteamId(2), SteamId(9)].into();
        let b: HashSet<SteamId> = [SteamId(2), SteamId(5)].into();
        let again: HashSet<SteamId> = [SteamId(9), SteamId(2)].into();
        assert_ne!(recent_key(&a), recent_key(&b), "same size, other players");
        assert_eq!(recent_key(&a), recent_key(&again));
    }

    #[test]
    fn filters_keep_recent_tagged_or_linked_players() {
        let p = list();
        let recent: HashSet<SteamId> = [SteamId(2), SteamId(9)].into();
        let by = (SortBy::LastMet, true);
        let with = |f: Filter| ids(&p, &shown(&p, "", &f, by, &recent));
        assert_eq!(with(Filter::Recent), [2]);
        assert_eq!(with(Filter::Tag("laggy".into())), [1, 3]);
        assert_eq!(with(Filter::Linked), [3]);
        // The search narrows a filter further.
        let both = shown(&p, "pale", &Filter::Tag("laggy".into()), by, &recent);
        assert_eq!(ids(&p, &both), [3]);
    }

    #[test]
    fn sorting_goes_both_ways_and_ignores_letter_case() {
        let p = list();
        let none = HashSet::new();
        let sorted = |by| ids(&p, &shown(&p, "", &Filter::All, by, &none));
        // The unnamed player is listed under their ID, "4".
        assert_eq!(sorted((SortBy::Name, false)), [4, 2, 1, 3]);
        assert_eq!(sorted((SortBy::Name, true)), [3, 1, 2, 4]);
        assert_eq!(sorted((SortBy::TimesMet, true)), [1, 2, 3, 4]);
        assert_eq!(sorted((SortBy::TimesMet, false)), [4, 3, 2, 1]);
        assert_eq!(sorted((SortBy::Character, false)), [4, 2, 1, 3]);
    }

    #[test]
    fn the_most_used_tags_get_the_chips() {
        let p = list();
        assert_eq!(top_tags(&p, 4), ["laggy", "cheater"]);
        assert_eq!(top_tags(&p, 1), ["laggy"]);
        assert!(top_tags(&[], 4).is_empty());
    }

    #[test]
    fn odd_names_sort_and_search_without_trouble() {
        let mut p = list();
        p.push(known(5, "灰の騎士", "", 1, 50));
        p.push(known(6, "Пепел", "e\u{301}", 1, 40));
        p.push(known(7, "\u{200B}", "\n", 1, 30));
        let none = HashSet::new();
        let by = (SortBy::LastMet, true);
        let find = |text: &str| ids(&p, &shown(&p, text, &Filter::All, by, &none));
        assert_eq!(find("騎"), [5]);
        assert_eq!(find("пеп"), [6]);
        assert_eq!(find("\u{301}"), [6]);
        for sort in [SortBy::Name, SortBy::Character] {
            for down in [false, true] {
                assert_eq!(shown(&p, "", &Filter::All, (sort, down), &none).len(), 7);
            }
        }
    }

    #[test]
    fn a_suggestion_says_why_and_tells_its_accounts_apart() {
        let same = Suggestion {
            a: SteamId(76561190000000011),
            b: SteamId(76561190000000022),
            evidence: vec![
                LinkEvidence::SameAddress("00".into()),
                LinkEvidence::SameSteamName("< blank >\n".into()),
            ],
        };
        assert_eq!(
            evidence(&same),
            "Both played from the same connection and used the same Steam name, “< blank >”."
        );
        let mut a = known(76561190000000011, "< blank >", "Wren", 3, people::now_ns());
        let b = known(76561190000000022, "< blank >", "", 0, 0);
        assert_eq!(
            account_facts(a.steam_id, Some(&a)),
            "7656…0011 · Wren · met 3 times, last today"
        );
        assert_eq!(account_facts(b.steam_id, Some(&b)), "7656…0022 · never met");
        assert_eq!(account_facts(SteamId(9), None), "9 · never met");
        a.times_met = 1;
        assert_eq!(
            account_facts(a.steam_id, Some(&a)),
            "7656…0011 · Wren · met once, today"
        );
        // The same name twice: the short IDs tell them apart.
        assert_eq!(called(a.steam_id, Some(&a), false), "< blank >");
        assert_eq!(called(a.steam_id, Some(&a), true), "< blank > (7656…0011)");
        assert_eq!(called(SteamId(9), None, false), "9");
        let blank = known(3, "  ", "", 1, 0);
        assert_eq!(called(blank.steam_id, Some(&blank), false), people::NO_NAME);
    }

    #[test]
    fn every_sortable_column_has_its_sort() {
        for col in SORTABLE {
            assert!(SORTS.iter().any(|(c, _)| *c == col), "column {col}");
        }
        assert_eq!(SORTS.len(), SORTABLE.len());
    }
}
