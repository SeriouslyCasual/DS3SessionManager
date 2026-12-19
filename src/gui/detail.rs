//! The Details panel: everything about one player, at the right of the
//! Session page. Three parts, as tabs:
//!
//! - **Connection**: every figure and conclusion about the connection
//!   (`rows::connection`); technical terms are allowed here.
//! - **Character**: what the game says about the character, in full.
//! - **History**: earlier meetings, the names used, the user's note and
//!   tags (edited here; the tag field offers the tags in use and the
//!   built-in ones), the account the game copy is lent from, and the linked
//!   accounts with why each is linked. Each account named opens its own
//!   Details ([`Action::ShowAccount`]) and has a link to its Steam profile.
//!
//! Names are shown by `people::shown_name`: a blank one as "(no name)", a
//! line break as a space; what is stored and copied stays as it is.
//!
//! The panel changes nothing itself: what the user asks for comes back as
//! [`Action`]s, which the window carries out (`mod.rs`). The same actions
//! come from a row's menu and its expanded part (`session.rs`).

use super::icons::{self, Icon};
use super::parts::{self, ButtonKind};
use super::people::{self, Linked, Person, shown_name};
use super::rows::{RowView, Section, Sheet};
use super::theme;
use crate::model::SteamId;
use eframe::egui::{
    self, Align, CornerRadius, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
};

/// The panel's width when none is remembered, and its limits.
pub const WIDTH: f32 = 300.0;
pub const WIDTH_MIN: f32 = 260.0;
pub const WIDTH_MAX: f32 = 440.0;
/// The panel's inner margin.
const PAD: f32 = 14.0;
/// The height of a one-line fact.
const FACT_H: f32 = 20.0;

/// What the user asked for, on a row, in its menu or in the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Expand or fold the row with this key.
    Toggle(u64),
    /// Open the panel for the row with this key, on this tab, with the
    /// keyboard in this field.
    Details(u64, Option<Tab>, Option<Focus>),
    CloseDetails,
    OpenProfile(SteamId),
    /// Open the Details panel of this account on History, on the Players
    /// page (or the Blocks page, when that is shown): an account named in
    /// the panel or in a suggestion.
    ShowAccount(SteamId),
    CopyId(SteamId),
    Block(SteamId, String),
    Unblock(SteamId, String),
    TempBlock(SteamId, String),
    SaveNote(SteamId, String),
    AddTag(SteamId, String),
    RemoveTag(SteamId, String),
    /// Count two accounts as one person (with their names, for the
    /// message), or never suggest the pair again.
    Link(SteamId, SteamId, String),
    DismissLink(SteamId, SteamId),
    /// Take the account out of its group of linked accounts.
    Unlink(SteamId, String),
    /// Keep a temporary block as a normal Steam block.
    KeepTemporary(SteamId, String),
    /// Remove the block of the address with this hash.
    RemoveAddress([u8; 16]),
    /// Forget that this player, or every player, probably blocked the user.
    ForgetBlockedMe(SteamId, String),
    ClearBlockedMe,
    /// Open Steam's own page of blocked players.
    OpenBlockedPage,
    /// Run the thorough check of the user's own connection.
    ThoroughCheck,
    /// Go to the Connection page.
    ShowConnection,
    /// Start monitoring again after it stopped.
    Reconnect,
    /// Start ds3sm again with administrator rights and close this window.
    RestartElevated,
    /// Open the Settings page on its Data part.
    ShowData,
    /// Open the data folder in Windows Explorer.
    OpenDataFolder,
    /// Open the folder of the problem reports (`report.rs`).
    OpenReports,
    /// Go to the Session page and open the panel for the row with this key
    /// (a toast's "Details", from any page).
    ShowPlayer(u64),
    /// Leave the session: the Leave button was pressed a second time in
    /// time (`actions` feature).
    #[cfg(feature = "actions")]
    Leave,
    /// Make the game re-read its block list now (`actions` feature).
    #[cfg(feature = "actions")]
    RefreshBlocks,
    /// The monitor's two switches were changed (`actions` feature).
    #[cfg(feature = "actions")]
    SetSwitches(crate::actions::Switches),
}

/// The panel's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Connection,
    Character,
    History,
}

/// Where the keyboard goes when the panel opens: a field of the History
/// tab, or the panel itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Note,
    Tag,
    /// The panel's close button, the first of its controls: for a panel
    /// opened from the keyboard, so the next Tab goes on into the panel.
    Panel,
}

/// The open panel: whose it is and what the user has typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    /// The row's key.
    pub key: u64,
    pub tab: Option<Tab>,
    /// The note as typed, and the stored note it started from.
    note: String,
    note_stored: Option<String>,
    /// Whose note it is, and whether its field had the keyboard in the
    /// last frame: a note still being typed is neither replaced by a
    /// re-read nor dropped when the panel closes by itself.
    note_of: Option<SteamId>,
    typing: bool,
    tag: String,
    /// The field to give the keyboard to on the next frame.
    pub focus: Option<Focus>,
    advanced: bool,
}

impl State {
    pub fn new(key: u64, tab: Option<Tab>, focus: Option<Focus>) -> Self {
        State {
            key,
            tab,
            note: String::new(),
            note_stored: None,
            note_of: None,
            typing: false,
            tag: String::new(),
            focus,
            advanced: false,
        }
    }
}

impl State {
    /// A note still being typed, for a panel that closes by itself (its
    /// player left): whose it is and the text, to be saved like a left
    /// field's.
    pub fn typed_note(&self) -> Option<(SteamId, String)> {
        let changed = self.note_stored.as_deref().map(str::trim) != Some(self.note.trim());
        self.note_of
            .filter(|_| self.typing && changed)
            .map(|id| (id, self.note.clone()))
    }
}

/// What the panel shows.
pub struct View<'a> {
    pub row: &'a RowView,
    /// The connection's facts (empty: the player has no session).
    pub connection: &'a [Section],
    pub person: Option<&'a Person>,
    /// On ds3sm's block list.
    pub listed: bool,
    /// Why notes, tags and blocks can't be used, when they can't.
    pub no_history: Option<&'a str>,
}

/// A Steam ID short enough for one line: its first and last four digits.
pub(super) fn short_id(id: SteamId) -> String {
    let s = id.to_string();
    if s.len() <= 10 {
        s
    } else {
        format!("{}…{}", &s[..4], &s[s.len() - 4..])
    }
}

/// What the History tab says after a linked account's name: its short
/// Steam ID, which tells apart accounts of one name, and why it is linked.
fn linked_facts(l: &Linked) -> String {
    format!("{} · {}", short_id(l.id), l.why.words())
}

/// The name an account named in the panel goes by: its Steam name as
/// shown, cut to `people::NAME_MAX`, or "an account not met yet".
fn account_name(name: Option<&str>) -> String {
    name.map_or_else(|| "an account not met yet".to_owned(), people::cut_name)
}

/// The most tags the tag field's list offers at once.
const TAG_CHOICES: usize = 8;

/// What the tag field's list offers for `typed`: the `choices` (in their
/// order) the player has not got, those that start with the typed text
/// before those that hold it elsewhere (letter case ignored), then the
/// typed text itself as a new tag when it is none of them. Each is (the
/// tag, what the list shows).
fn tag_offer(choices: &[String], have: &[String], typed: &str) -> Vec<(String, String)> {
    let t = typed.trim().to_lowercase();
    let free = choices.iter().filter(|c| !have.contains(c));
    let starts = free.clone().filter(|c| c.starts_with(&t));
    let inside = free.filter(|c| !c.starts_with(&t) && c.contains(&t));
    let mut out: Vec<(String, String)> = starts
        .chain(inside)
        .take(TAG_CHOICES)
        .map(|c| (c.clone(), c.clone()))
        .collect();
    let new = !t.is_empty() && !choices.contains(&t) && !have.contains(&t);
    if new && crate::history::clean_tag(&t).is_ok() {
        out.push((t.clone(), format!("Add “{t}”")));
    }
    out
}

/// An account named in the History tab: its name (a link to its Details
/// when the history knows it), muted facts after it, and a link to its
/// Steam profile.
fn account_line(
    ui: &mut Ui,
    lead: Option<&str>,
    id: SteamId,
    name: &str,
    known: bool,
    facts: Option<&str>,
    out: &mut Vec<Action>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_S, theme::GAP_XS);
        let small = |text: &str, ink| {
            egui::RichText::new(text)
                .size(theme::SIZE_SMALL + 1.0)
                .color(ink)
        };
        if let Some(lead) = lead {
            ui.label(small(lead, theme::MUTED));
        }
        if known {
            let open = parts::link(ui, name);
            if open.clicked() {
                out.push(Action::ShowAccount(id));
            }
            parts::tooltip(open, "Open the Details");
        } else {
            ui.label(small(name, theme::TEXT));
        }
        if let Some(facts) = facts {
            ui.label(small(facts, theme::MUTED));
        }
        if parts::link(ui, "Steam profile").clicked() {
            out.push(Action::OpenProfile(id));
        }
    });
}

/// The History tab's line about earlier sessions in which the player's
/// game reported another ID (`n` of them, the last at `last`), as the
/// command line words it.
fn altered_line(n: i64, last: i128) -> String {
    let sessions = if n == 1 {
        "1 session".to_owned()
    } else {
        format!("{n} sessions")
    };
    format!(
        "Their game reported another ID in {sessions}, last {}.",
        people::ago_now(last)
    )
}

/// The History tab's line about sessions in which the player's game
/// reported the Steam ID `reported` in place of their own.
fn reported_line(reported: &str, n: i64, last: i128) -> String {
    let sessions = if n == 1 {
        "1 session".to_owned()
    } else {
        format!("{n} sessions")
    };
    format!(
        "Their game reported the Steam ID {reported} in place of their own in {sessions}, \
         last {}.",
        people::ago_now(last)
    )
}

/// The History tab's line about sessions in which the stat check found
/// the player's attributes invalid: the numbers kept (`statcheck::mark`),
/// the sessions and the last of them.
fn invalid_line(found: &str, n: i64, last: i128) -> String {
    let sessions = if n == 1 {
        "1 session".to_owned()
    } else {
        format!("{n} sessions")
    };
    format!(
        "Invalid stats in {sessions}, last {}: {found}.",
        people::ago_now(last)
    )
}

pub(super) fn muted(ui: &mut Ui, text: &str) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(theme::SIZE_SMALL + 1.0)
                .color(theme::MUTED),
        )
        .wrap(),
    );
}

pub(super) fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(theme::GAP_M);
    ui.label(
        egui::RichText::new(text)
            .size(theme::SIZE_SMALL)
            .color(theme::MUTED),
    );
    ui.add_space(theme::GAP_XS + 2.0);
}

/// One fact: its label at the left, its value at the right. A value too
/// long for the line is cut, and whole on hover.
pub(super) fn fact(ui: &mut Ui, label: &str, value: &str) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, FACT_H), Sense::hover());
    let font = theme::text(theme::SIZE_SMALL + 1.0);
    let label_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), theme::MUTED);
    let label_w = label_galley.size().x;
    ui.painter().galley(
        Pos2::new(rect.left(), rect.center().y - label_galley.size().y / 2.0),
        label_galley,
        theme::MUTED,
    );
    let room = value_room(width, label_w);
    let mut job = egui::text::LayoutJob::simple_singleline(value.to_owned(), font, theme::TEXT);
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let elided = galley.elided;
    let pos = Pos2::new(
        rect.right() - galley.size().x,
        rect.center().y - galley.size().y / 2.0,
    );
    let value_rect = Rect::from_min_size(pos, galley.size());
    ui.painter().galley(pos, galley, theme::TEXT);
    if elided {
        let response = ui.interact(value_rect, ui.scope_id().with(label), Sense::hover());
        parts::tooltip(response, value);
    }
}

/// One fact in the panel: as [`fact`], but a value too long for the line
/// goes on over more lines at the right, so nothing of it is cut (an
/// item's upgrade level included).
fn fact_wrapped(ui: &mut Ui, label: &str, value: &str) {
    let width = ui.available_width();
    let font = theme::text(theme::SIZE_SMALL + 1.0);
    let label_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), theme::MUTED);
    let room = value_room(width, label_galley.size().x);
    let mut job = egui::text::LayoutJob::simple(value.to_owned(), font, theme::TEXT, room);
    job.halign = Align::RIGHT;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    // One line keeps the height of a plain fact; more add their own.
    let first_h = galley.rows.first().map_or(0.0, |r| r.rect().height());
    let height = (galley.size().y + FACT_H - first_h).max(FACT_H);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let top = rect.top() + (FACT_H - first_h) / 2.0;
    ui.painter().galley(
        Pos2::new(
            rect.left(),
            rect.top() + (FACT_H - label_galley.size().y) / 2.0,
        ),
        label_galley,
        theme::MUTED,
    );
    // Rows aligned right end at the position given.
    ui.painter()
        .galley(Pos2::new(rect.right(), top), galley, theme::TEXT);
}

/// The width a fact's value keeps beside a label `label_w` wide, in a
/// line `width` wide.
fn value_room(width: f32, label_w: f32) -> f32 {
    (width - label_w - theme::GAP_M).max(40.0)
}

/// The groups of facts, one after another; the folded ones behind a line
/// that opens them.
fn sections(ui: &mut Ui, list: &[Section], advanced: &mut bool, out: &mut Vec<Action>) {
    let _ = out;
    for s in list {
        if s.folded {
            ui.add_space(theme::GAP_M);
            let label = if *advanced {
                format!("Hide: {}", s.title.to_lowercase())
            } else {
                format!("{}: detectors, relay endpoints", s.title)
            };
            if parts::link(ui, &label).clicked() {
                *advanced = !*advanced;
            }
            if !*advanced {
                continue;
            }
            ui.add_space(theme::GAP_XS);
        } else if !s.title.is_empty() {
            heading(ui, s.title);
        }
        for (label, value) in &s.facts {
            fact_wrapped(ui, label, value);
        }
        if !s.notes.is_empty() {
            ui.add_space(theme::GAP_XS);
        }
        for note in &s.notes {
            muted(ui, note);
        }
    }
}

/// The health bar: how much of the most the character can have is left.
pub fn health_bar(ui: &mut Ui, hp: u32, max_hp: u32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), Sense::hover());
    let radius = CornerRadius::same(3);
    ui.painter().rect_filled(rect, radius, theme::PANEL_HOVER);
    if max_hp > 0 {
        let share = (hp as f32 / max_hp as f32).clamp(0.0, 1.0);
        let filled = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.left() + rect.width() * share, rect.bottom()),
        );
        ui.painter().rect_filled(filled, radius, theme::HEALTH);
    }
}

/// The Character tab's groups of facts.
fn character(sheet: &Sheet) -> Vec<Section> {
    let fact = |label: &str, value: String| (label.to_owned(), value);
    let mut first = vec![fact("In your world as", sheet.side.clone())];
    if let Some(c) = &sheet.covenant {
        first.push(fact("Covenant", c.clone()));
    }
    first.push(fact("Soul level", sheet.level.to_string()));
    first.push(fact(
        "Highest weapon upgrade",
        format!("+{}", sheet.weapon_level),
    ));
    first.push(fact("Focus", sheet.focus.to_string()));
    first.push(fact("Stamina", sheet.stamina.to_string()));
    first.push(fact("Slot in the game", sheet.slot.to_string()));
    if let Some(lender) = &sheet.lender {
        first.push(fact("Game copy lent by", lender.clone()));
    }
    let mut out = vec![Section {
        facts: first,
        ..Section::default()
    }];
    // What the stat check found, before the figures it is about.
    if !sheet.checks.is_empty() {
        let invalid = sheet.checks.iter().any(|(bad, _)| *bad);
        let mut facts = Vec::new();
        if let Some(real) = sheet.real_level {
            facts.push(fact("Level by the attributes", real.to_string()));
            let (word, by) = if real >= sheet.level {
                ("Levels over", real - sheet.level)
            } else {
                ("Levels under", sheet.level - real)
            };
            facts.push(fact(word, by.to_string()));
        }
        out.push(Section {
            title: if invalid {
                "Stat check: invalid stats"
            } else {
                "Stat check"
            },
            facts,
            notes: sheet.checks.iter().map(|(_, text)| text.clone()).collect(),
            folded: false,
        });
    }
    out.push(Section {
        title: "Attributes",
        facts: sheet
            .attributes
            .iter()
            .map(|(name, v)| {
                let long = match *name {
                    "VIG" => "Vigor",
                    "ATN" => "Attunement",
                    "END" => "Endurance",
                    "VIT" => "Vitality",
                    "STR" => "Strength",
                    "DEX" => "Dexterity",
                    "INT" => "Intelligence",
                    "FTH" => "Faith",
                    _ => "Luck",
                };
                fact(long, v.to_string())
            })
            .collect(),
        ..Section::default()
    });
    out.push(Section {
        title: "Equipment",
        facts: sheet
            .items
            .iter()
            .map(|i| {
                let name = if i.plus.is_empty() {
                    i.name.clone()
                } else {
                    format!("{} {}", i.name, i.plus)
                };
                fact(i.slot, name)
            })
            .collect(),
        notes: if sheet.items.is_empty() {
            vec!["Nothing equipped that ds3sm knows by name.".into()]
        } else {
            Vec::new()
        },
        folded: false,
    });
    out
}

/// A tag with a small cross: a click removes it.
fn tag_chip(ui: &mut Ui, text: &str) -> egui::Response {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), theme::text(theme::SIZE_SMALL), theme::TEXT);
    let cross = 10.0;
    let size = Vec2::new(galley.size().x + 2.0 * theme::GAP_S + cross + 4.0, 22.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            format!("Remove the tag {text}"),
        )
    });
    parts::keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        let hot = response.hovered() || response.has_focus();
        let line = if hot { theme::MUTED } else { theme::LINE };
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, line), StrokeKind::Inside);
        if response.has_focus() {
            ui.painter()
                .rect_stroke(rect.expand(2.0), radius, theme::FOCUS, StrokeKind::Outside);
        }
        ui.painter().galley(
            Pos2::new(
                rect.left() + theme::GAP_S,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            theme::TEXT,
        );
        let r = Rect::from_center_size(
            Pos2::new(rect.right() - theme::GAP_S - cross / 2.0, rect.center().y),
            Vec2::splat(cross),
        );
        let ink = if hot { theme::TEXT } else { theme::MUTED };
        icons::paint(ui.painter(), r, Icon::Close, ink);
    }
    parts::tooltip(response, "Remove this tag")
}

/// The History tab.
fn history(ui: &mut Ui, state: &mut State, view: &View<'_>, id: SteamId, out: &mut Vec<Action>) {
    let empty = Person::default();
    let person = view.person.unwrap_or(&empty);
    match view.row.met {
        Some((times, last)) => {
            let times = if times == 1 {
                "once".to_owned()
            } else {
                format!("{times} times")
            };
            fact_wrapped(ui, "Met before", &times);
            fact_wrapped(ui, "Last time", &people::ago_now(last));
        }
        None => fact_wrapped(ui, "Met before", "not that ds3sm remembers"),
    }
    // The IDs their game reported, when the history has them; else the
    // bare fact (sessions from before the ID was kept, or an unreadable ID).
    if person.ids_reported.is_empty()
        && let Some(line) = view.row.id_altered.map(|(n, last)| altered_line(n, last))
    {
        ui.add_space(theme::GAP_XS);
        muted(ui, &line);
    }
    for (reported, sessions, last) in &person.ids_reported {
        ui.add_space(theme::GAP_XS);
        muted(ui, &reported_line(reported, *sessions, *last));
    }
    for (found, sessions, last) in &person.invalid_stats {
        ui.add_space(theme::GAP_XS);
        muted(ui, &invalid_line(found, *sessions, *last));
    }
    let names = |list: &[String]| {
        list.iter()
            .map(|n| shown_name(n))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !person.steam_names.is_empty() {
        fact_wrapped(ui, "Steam names used", &names(&person.steam_names));
    }
    if !person.char_names.is_empty() {
        fact_wrapped(ui, "Characters", &names(&person.char_names));
    }
    if let Some(why) = view.no_history {
        ui.add_space(theme::GAP_S);
        muted(
            ui,
            &format!(
                "Notes, tags and blocks need the player history, which is not available: {why}"
            ),
        );
        return;
    }

    // The note: one line, saved when the field is left or Enter is pressed.
    heading(ui, "Note");
    if state.note_stored.as_deref() != Some(person.note.as_str())
        && state.focus != Some(Focus::Note)
        && !state.typing
    {
        // First look, or the note changed elsewhere while not being typed.
        state.note = person.note.clone();
        state.note_stored = Some(person.note.clone());
    }
    let width = ui.available_width();
    let field = parts::field(ui, &mut state.note, "Add a note", Some(Icon::Note), width);
    if state.focus == Some(Focus::Note) {
        field.request_focus();
        state.focus = None;
    }
    state.note_of = Some(id);
    state.typing = field.has_focus();
    if field.lost_focus() && state.note.trim() != person.note {
        out.push(Action::SaveNote(id, state.note.clone()));
        state.note_stored = None;
    }

    heading(ui, "Tags");
    // With no tags the field follows the heading, as the note's does.
    if !person.tags.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(theme::GAP_XS);
            for tag in &person.tags {
                if tag_chip(ui, tag).clicked() {
                    out.push(Action::RemoveTag(id, tag.clone()));
                }
            }
        });
        ui.add_space(theme::GAP_XS);
    }
    // The list of tags opens under the field while it has the keyboard.
    // A tag is added by Enter, a click in the list, or leaving the field
    // with text in it; Escape drops what was typed.
    let (field, taken) = parts::field_with_choices(
        ui,
        "tag",
        &mut state.tag,
        "Add a tag",
        Some(Icon::Tag),
        width,
        "Enter to add",
        |typed| tag_offer(&person.tag_choices, &person.tags, typed),
    );
    if state.focus == Some(Focus::Tag) {
        field.request_focus();
        state.focus = None;
    }
    if let Some(tag) = taken {
        state.tag.clear();
        out.push(Action::AddTag(id, tag));
    } else if field.lost_focus() {
        let (entered, escaped) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if escaped {
            state.tag.clear();
        } else if !state.tag.trim().is_empty() {
            out.push(Action::AddTag(id, std::mem::take(&mut state.tag)));
            if entered {
                // Ready for the next tag.
                field.request_focus();
            }
        }
    }

    heading(ui, "Linked accounts");
    if let Some(l) = &person.lender {
        let name = l
            .name
            .as_deref()
            .map_or_else(|| short_id(l.id), people::cut_name);
        let facts = l.name.is_some().then(|| short_id(l.id));
        account_line(
            ui,
            Some("Plays on a copy lent by"),
            l.id,
            &name,
            l.known,
            facts.as_deref(),
            out,
        );
        ui.add_space(theme::GAP_XS);
    }
    if person.linked.is_empty() {
        muted(ui, "None.");
    } else {
        muted(ui, "Counted as the same person:");
        for l in &person.linked {
            let facts = linked_facts(l);
            let name = account_name(l.name.as_deref());
            account_line(ui, None, l.id, &name, true, Some(&facts), out);
        }
        ui.add_space(theme::GAP_XS);
        if parts::link(ui, "Unlink this account").clicked() {
            out.push(Action::Unlink(id, view.row.called()));
        }
    }

    ui.add_space(theme::GAP_L);
    let called = view.row.called();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::splat(theme::GAP_S);
        if view.listed {
            if parts::button(ui, ButtonKind::Plain, Some(Icon::Block), "Unblock").clicked() {
                out.push(Action::Unblock(id, called.clone()));
            }
        } else if parts::button(ui, ButtonKind::Danger, Some(Icon::Block), "Block").clicked() {
            out.push(Action::Block(id, called.clone()));
        }
        if parts::button(ui, ButtonKind::Plain, Some(Icon::Clock), "Temporary block").clicked() {
            out.push(Action::TempBlock(id, called.clone()));
        }
    });
}

/// The row of tab names; the chosen one is underlined in ember.
fn tabs(ui: &mut Ui, available: &[(Tab, &str)], chosen: &mut Tab) {
    let full = ui.available_rect_before_wrap();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::GAP_L;
        for (tab, name) in available {
            let on = tab == chosen;
            let ink = if on { theme::TEXT } else { theme::MUTED };
            let galley =
                ui.painter()
                    .layout_no_wrap((*name).to_owned(), theme::text(theme::SIZE_BODY), ink);
            let size = Vec2::new(galley.size().x, 28.0);
            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *name)
            });
            parts::keep_in_view(&response);
            let ink = if response.hovered() || response.has_focus() || on {
                theme::TEXT
            } else {
                theme::MUTED
            };
            ui.painter().galley_with_override_text_color(
                Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.0),
                galley,
                ink,
            );
            if on {
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left(), rect.bottom() - 1.0),
                        Pos2::new(rect.right(), rect.bottom() - 1.0),
                    ],
                    Stroke::new(2.0, theme::EMBER),
                );
            }
            if response.has_focus() {
                ui.painter().rect_stroke(
                    rect.expand(2.0),
                    CornerRadius::same(theme::RADIUS),
                    theme::FOCUS,
                    StrokeKind::Outside,
                );
            }
            if response.clicked() {
                *chosen = *tab;
            }
        }
    });
    let y = ui.cursor().top();
    ui.painter().line_segment(
        [
            Pos2::new(full.left() - PAD, y),
            Pos2::new(full.right() + PAD, y),
        ],
        Stroke::new(1.0, theme::LINE),
    );
}

/// The panel's surface: one step above the page, with a line at its left.
pub fn frame() -> egui::Frame {
    egui::Frame::new().fill(theme::PANEL).inner_margin(PAD)
}

/// Draw the panel into `ui`. Returns what the user asked for.
pub fn show(ui: &mut Ui, state: &mut State, view: &View<'_>) -> Vec<Action> {
    let mut out = Vec::new();
    let row = view.row;
    // The line between the page and the panel.
    let edge = ui.max_rect().expand(PAD);
    ui.painter().line_segment(
        [edge.left_top(), edge.left_bottom()],
        Stroke::new(1.0, theme::LINE),
    );
    ui.spacing_mut().item_spacing.y = 0.0;

    // Who: the name, the other name and the Steam ID, and the way out.
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            let close = parts::icon_button(ui, Icon::Close, "Close details");
            if state.focus == Some(Focus::Panel) {
                close.request_focus();
                state.focus = None;
            }
            if close.clicked() {
                out.push(Action::CloseDetails);
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(row.lead.as_str())
                            .font(theme::strong(15.0))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = theme::GAP_XS;
                    let mut sub = Vec::new();
                    if row.character_name.is_some() {
                        let other = if row.lead == row.steam_name {
                            row.character_name.as_deref().unwrap_or_default()
                        } else {
                            row.steam_name.as_str()
                        };
                        sub.push(other.to_owned());
                    }
                    if let Some(id) = row.steam_id {
                        sub.push(short_id(id));
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(sub.join(" · "))
                                .size(theme::SIZE_SMALL + 1.0)
                                .color(theme::MUTED),
                        )
                        .truncate(),
                    );
                    if let Some(id) = row.steam_id {
                        // Small, to sit in the line of text.
                        let copy = parts::icon_button_sized(
                            ui,
                            Icon::Copy,
                            "Copy the Steam ID",
                            18.0,
                            14.0,
                        );
                        if copy.clicked() {
                            out.push(Action::CopyId(id));
                        }
                    }
                });
            });
        });
    });
    ui.add_space(theme::GAP_S);

    let mut available: Vec<(Tab, &str)> = Vec::new();
    if !view.connection.is_empty() {
        available.push((Tab::Connection, "Connection"));
    }
    if row.sheet.is_some() {
        available.push((Tab::Character, "Character"));
    }
    if row.steam_id.is_some() {
        available.push((Tab::History, "History"));
    }
    let Some(first) = available.first().map(|(t, _)| *t) else {
        muted(ui, "Nothing more is known about this player yet.");
        return out;
    };
    // The tab asked for, if this player has it; else the first they have.
    let mut chosen = state
        .tab
        .filter(|t| available.iter().any(|(a, _)| a == t))
        .unwrap_or(first);
    tabs(ui, &available, &mut chosen);
    state.tab = Some(chosen);
    ui.add_space(theme::GAP_M);

    // Whether the scroll bar showed last frame: the content then keeps
    // clear of it, so right-aligned values and buttons are never under it.
    let bar_id = ui.scope_id().with("details-bar");
    let bar_shown = ui.data(|d| d.get_temp::<bool>(bar_id)).unwrap_or(false);
    let scroll = ui.spacing().scroll;
    let room = bar_room(bar_shown, scroll.bar_width + scroll.bar_outer_margin);
    let output = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_max_width((ui.available_width() - room).max(0.0));
            ui.spacing_mut().item_spacing.y = 0.0;
            match chosen {
                Tab::Connection => sections(ui, view.connection, &mut state.advanced, &mut out),
                Tab::Character => {
                    if let Some(sheet) = &row.sheet {
                        fact_wrapped(ui, "Health", &format!("{} / {}", sheet.hp, sheet.max_hp));
                        ui.add_space(theme::GAP_XS);
                        health_bar(ui, sheet.hp, sheet.max_hp);
                        ui.add_space(theme::GAP_S);
                        let mut open = true;
                        sections(ui, &character(sheet), &mut open, &mut out);
                    }
                }
                Tab::History => {
                    if let Some(id) = row.steam_id {
                        history(ui, state, view, id, &mut out);
                    }
                }
            }
            if let Some(id) = row.steam_id {
                ui.add_space(theme::GAP_L);
                if parts::link(ui, "Open Steam profile").clicked() {
                    out.push(Action::OpenProfile(id));
                }
            }
            ui.add_space(theme::GAP_M);
        });
    let shown = output.content_size.y > output.inner_rect.height() + 0.5;
    if shown != bar_shown {
        ui.data_mut(|d| d.insert_temp(bar_id, shown));
        ui.ctx().request_repaint();
    }
    out
}

/// The room the panel's content keeps on the right for the scroll bar,
/// `bar` wide with its margin: the bar and a small gap while it shows,
/// none otherwise.
fn bar_room(shown: bool, bar: f32) -> f32 {
    if shown { bar + theme::GAP_XS } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::rows::Item;

    #[test]
    fn an_altered_id_is_worded_as_the_command_line_words_it() {
        let now = people::now_ns();
        assert_eq!(
            altered_line(1, now),
            "Their game reported another ID in 1 session, last today."
        );
        assert_eq!(
            altered_line(3, now - 2 * 86_400 * 1_000_000_000),
            "Their game reported another ID in 3 sessions, last 2 days ago."
        );
        assert_eq!(
            reported_line("76561190000004821", 2, now),
            "Their game reported the Steam ID 76561190000004821 in place of their own in 2 \
             sessions, last today."
        );
    }

    #[test]
    fn a_value_keeps_its_room_beside_the_label() {
        assert_eq!(value_room(300.0, 100.0), 300.0 - 100.0 - theme::GAP_M);
        assert_eq!(value_room(100.0, 100.0), 40.0);
    }

    #[test]
    fn a_long_steam_id_is_shortened_and_a_short_one_kept() {
        assert_eq!(short_id(SteamId(76561190000004821)), "7656…4821");
        assert_eq!(short_id(SteamId(42)), "42");
    }

    #[test]
    fn a_linked_account_says_who_it_is_and_why_it_is_linked() {
        let l = Linked {
            id: SteamId(76561190000004821),
            name: Some("Grey\nAbbot II".into()),
            why: people::LinkWhy::LentTheirCopy,
        };
        assert_eq!(linked_facts(&l), "7656…4821 · lent them their copy");
        assert_eq!(account_name(l.name.as_deref()), "Grey Abbot II");
        assert_eq!(account_name(None), "an account not met yet");
        assert_eq!(account_name(Some(" ")), people::NO_NAME);
    }

    #[test]
    fn the_tag_list_offers_unused_tags_matching_what_is_typed() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let choices = list(&[
            "laggy",
            "cheater",
            "friendly",
            "vpn",
            "slow lag",
            "good fight",
        ]);
        let have = list(&["vpn"]);
        let tags = |typed: &str| -> Vec<String> {
            tag_offer(&choices, &have, typed)
                .into_iter()
                .map(|(t, _)| t)
                .collect()
        };
        // Nothing typed: every tag the player hasn't got, in order.
        assert_eq!(
            tags(""),
            ["laggy", "cheater", "friendly", "slow lag", "good fight"]
        );
        // Those that start with it first; letter case and spaces ignored.
        assert_eq!(tags(" LAG"), ["laggy", "slow lag", "lag"]);
        assert_eq!(tags("ght"), ["good fight", "ght"]);
        // A new tag is offered to add; a tag the player has, never.
        let offer = tag_offer(&choices, &have, "Parry God");
        assert_eq!(offer, [("parry god".into(), "Add “parry god”".into())]);
        assert!(tags("vpn").is_empty());
        assert_eq!(tags("laggy"), ["laggy"]);
        // A tag too long to keep is not offered.
        assert!(tags(&"x".repeat(crate::history::TAG_MAX + 1)).is_empty());
        // Any script.
        assert_eq!(tags("ЛАГ"), ["лаг"]);
    }

    #[test]
    fn the_character_tab_names_every_attribute_and_item() {
        let sheet = Sheet {
            items: vec![Item {
                name: "Longsword".into(),
                plus: "+5".into(),
                slot: "Right hand",
                glyph: Icon::Sword,
                picture: None,
            }],
            hp: 900,
            max_hp: 1000,
            level: 120,
            weapon_level: 10,
            focus: 93,
            stamina: 160,
            attributes: [
                ("VIG", 39),
                ("ATN", 10),
                ("END", 30),
                ("VIT", 15),
                ("STR", 16),
                ("DEX", 40),
                ("INT", 9),
                ("FTH", 9),
                ("LCK", 7),
            ],
            side: "White phantom".into(),
            covenant: None,
            slot: 2,
            lender: Some("Brine Abbot".into()),
            real_level: None,
            checks: Vec::new(),
        };
        let s = character(&sheet);
        assert_eq!(s.len(), 3);
        // What the stat check found comes before the attributes.
        let found = Sheet {
            real_level: Some(163),
            checks: vec![(true, "The attributes add up to level 163.".into())],
            ..sheet.clone()
        };
        let s = character(&found);
        assert_eq!(s.len(), 4);
        assert_eq!(s[1].title, "Stat check: invalid stats");
        assert_eq!(
            s[1].facts,
            [
                ("Level by the attributes".into(), "163".into()),
                ("Levels over".into(), "43".into())
            ]
        );
        let s = character(&sheet);
        assert!(
            s[0].facts
                .contains(&("Game copy lent by".into(), "Brine Abbot".into()))
        );
        assert_eq!(s[1].facts.len(), 9);
        assert_eq!(s[1].facts[5], ("Dexterity".into(), "40".into()));
        assert_eq!(s[2].facts, [("Right hand".into(), "Longsword +5".into())]);
    }
}
