//! What ds3sm remembers about players, for the window: notes, tags, the
//! names they have used, and whether they are on ds3sm's block list.
//!
//! It all lives in the player history (`history.rs`, `runs/players.sqlite`),
//! the same file the monitor writes and `ds3sm-cli player` and `block`
//! edit. The window opens the file a second time, as those commands do
//! while a monitor runs: the database allows several readers and writers.
//!
//! - **Read**: a player's record is read when their row is expanded or
//!   their Details panel is open, and kept for [`KEEP`]; nothing is read
//!   for a row that shows none of it. The Players and Blocks pages read
//!   everything at once ([`People::lists`]), again only after the file
//!   changed and at most every [`LISTS_EVERY`]. The link suggestions
//!   compare every player with every other, so they are worked out on a
//!   short-lived helper thread (`gui-suggest`) with a handle of its own on
//!   the file, and shown when they arrive ([`People::load_suggestions`]).
//! - **Written here**: the note and the tags, links between accounts, and
//!   what the Blocks page removes (an address block, a temporary block's
//!   reminder, a "probably blocked you" mark). While a session is
//!   monitored the block list is changed by the monitor (`Command::Block`,
//!   `Command::Unblock`), which also puts the firewall rules in place; the
//!   window only remembers what it asked for until the file shows it
//!   ([`People::set_listed`]). With no monitor at work (no game running)
//!   the window writes a block itself, as `ds3sm-cli block` does.

use super::script;
use crate::blockedme::Mark;
use crate::history::{self, Block, History, Known, LinkSource, Suggestion};
use crate::model::SteamId;
use crate::tempblock::Stage;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// How long a record read from the file is used before it is read again
/// (the monitor adds names while the session runs).
const KEEP: Duration = Duration::from_secs(5);
/// How often the file is checked for block-list changes made elsewhere.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// How long a block or unblock the window asked for counts as done before
/// the file confirms it (the monitor carries it out on its next poll).
const ASKED_FOR: Duration = Duration::from_secs(5);
/// How often the pages' lists are read again while the file keeps changing
/// (the monitor writes to it during a session).
const LISTS_EVERY: Duration = Duration::from_secs(2);
/// How often link suggestions are worked out again without a change made
/// here (they compare every player with every other).
const SUGGEST_EVERY: Duration = Duration::from_secs(60);

/// What is remembered about one player.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
    /// Steam names and character names used, most recent first.
    pub steam_names: Vec<String>,
    pub char_names: Vec<String>,
    /// The user's note (empty: none) and tags, oldest first.
    pub note: String,
    pub tags: Vec<String>,
    /// What the stat check found in earlier and current sessions
    /// (`history::INVALID_STATS`): the numbers, the sessions they were
    /// seen in and the last time, most recent first.
    pub invalid_stats: Vec<(String, i64, i128)>,
    /// The Steam IDs the player's game reported in place of their own
    /// (`history::ID_REPORTED`), with the sessions each was seen in and
    /// the last time, most recent first.
    pub ids_reported: Vec<(String, i64, i128)>,
    /// Other accounts linked to this one as the same person, by Steam ID.
    pub linked: Vec<Linked>,
    /// The account this player's copy of the game is lent from, when the
    /// history recorded one (the newest).
    pub lender: Option<Lender>,
    /// The tags to offer when one is added: those in use, the most used
    /// first, then the built-in ones (`history::SUGGESTED_TAGS`).
    pub tag_choices: Vec<String>,
}

/// Why a linked account counts as the same person, as far as the history
/// tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkWhy {
    /// It lent this player their copy of the game.
    LentTheirCopy,
    /// It plays on a copy this player lent.
    PlaysTheirCopy,
    /// Both play on copies lent by the same account.
    SameLender,
    /// The user linked them.
    ByYou,
    /// A lent copy links it to another account of the group.
    LentCopy,
}

impl LinkWhy {
    /// In words, after the account's name.
    pub fn words(self) -> &'static str {
        match self {
            LinkWhy::LentTheirCopy => "lent them their copy",
            LinkWhy::PlaysTheirCopy => "plays on their copy",
            LinkWhy::SameLender => "same lender",
            LinkWhy::ByYou => "linked by you",
            LinkWhy::LentCopy => "through a lent copy",
        }
    }
}

/// One account linked to a player.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linked {
    pub id: SteamId,
    /// The Steam name it last used (`None`: never met).
    pub name: Option<String>,
    pub why: LinkWhy,
}

/// The account a player's copy of the game is lent from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lender {
    pub id: SteamId,
    /// The Steam name it last used (`None`: never met).
    pub name: Option<String>,
    /// The history knows the account (met, noted or tagged): its Details
    /// can be opened.
    pub known: bool,
}

/// A blocked address: never the address, only its salted hash, and the
/// players it was recorded for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressBlock {
    pub hash: [u8; 16],
    pub note: String,
    pub added_ns: i128,
    pub carriers: Vec<SteamId>,
}

/// Everything the Players and Blocks pages list, as the file held it at
/// the last read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lists {
    /// Everyone met, noted or tagged, most recently met first.
    pub players: Vec<Known>,
    /// ds3sm's own block list.
    pub blocks: Vec<Block>,
    pub addresses: Vec<AddressBlock>,
    /// Accounts blocked through a link: (account, the blocked account,
    /// whether the link came from a shared copy).
    pub linked: Vec<(SteamId, SteamId, bool)>,
    /// Temporary Steam blocks: (account, how far it got, since when, why).
    pub temporary: Vec<(SteamId, Stage, i128, String)>,
    /// Kept "probably blocked you" marks.
    pub blocked_me: Vec<(SteamId, Mark)>,
    /// Where each account stands in `players` ([`Lists::indexed`]).
    index: HashMap<SteamId, usize>,
}

impl Lists {
    /// The lists with `players` indexed by Steam ID, for
    /// [`Lists::player`]: done once per read, not per frame.
    pub fn indexed(mut self) -> Self {
        self.index = self
            .players
            .iter()
            .enumerate()
            .map(|(i, p)| (p.steam_id, i))
            .collect();
        self
    }

    /// The player with this Steam ID, if listed (the last one listed under
    /// it, should there be two).
    pub fn player(&self, id: SteamId) -> Option<&Known> {
        self.index.get(&id).and_then(|&i| self.players.get(i))
    }
}

enum Source {
    /// No history: off, or the file could not be opened (the reason).
    None(String),
    File(Box<History>),
}

/// The window's access to the player history.
pub struct People {
    source: Source,
    known: HashMap<SteamId, (Person, Instant)>,
    /// The tag choices of every record, and the stamp they were read at.
    tag_choices: Option<(u64, Vec<String>)>,
    /// Blocks and unblocks asked of the monitor and not yet in the file.
    asked: HashMap<SteamId, (bool, Instant)>,
    checked: Instant,
    /// Counts the changes of the file seen or made here.
    stamp: u64,
    lists: Lists,
    /// Counts the reads of the lists, so a page knows when they changed.
    lists_version: u64,
    /// The stamp the lists were read at (`None`: read them now) and when.
    lists_stamp: Option<u64>,
    lists_at: Instant,
    suggestions: Vec<Suggestion>,
    /// When the suggestions were last asked for (`None`: do it now).
    suggested_at: Option<Instant>,
    /// Where the file is (`None`: the history is kept in memory, and its
    /// suggestions are worked out here).
    path: Option<PathBuf>,
    /// Suggestions being worked out on the helper thread: the count of
    /// changes made here when they were asked for, and where they arrive.
    suggesting: Option<(u64, Receiver<anyhow::Result<Vec<Suggestion>>>)>,
    /// Counts the changes made here: suggestions asked for before one are
    /// dropped (a pair just dismissed or linked would show again).
    writes: u64,
}

/// The current time as the history stores it (Unix ns).
pub fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

impl People {
    fn with(source: Source) -> Self {
        People {
            source,
            known: HashMap::new(),
            tag_choices: None,
            asked: HashMap::new(),
            checked: Instant::now(),
            stamp: 0,
            lists: Lists::default(),
            lists_version: 0,
            lists_stamp: None,
            lists_at: Instant::now(),
            suggestions: Vec::new(),
            suggested_at: None,
            path: None,
            suggesting: None,
            writes: 0,
        }
    }

    /// Open the player history at `path` (made if it does not exist, as the
    /// monitor does).
    pub fn open(path: &Path) -> Self {
        let mut out = Self::with(match History::open(path) {
            Ok(h) => Source::File(Box::new(h)),
            Err(e) => Source::None(format!("{e:#}")),
        });
        out.path = Some(path.to_owned());
        out
    }

    /// Why notes, tags and blocks are not available, when they are not.
    pub fn unavailable(&self) -> Option<&str> {
        match &self.source {
            Source::None(why) => Some(why),
            Source::File(_) => None,
        }
    }

    /// The tags to offer when one is added ([`Person::tag_choices`]).
    fn tag_choices(h: &History) -> Vec<String> {
        let mut choices = h.tags_by_use().unwrap_or_default();
        for tag in history::SUGGESTED_TAGS {
            if !choices.iter().any(|t| t == tag) {
                choices.push(tag.to_owned());
            }
        }
        choices
    }

    fn read(h: &History, id: SteamId, tag_choices: Vec<String>) -> Person {
        // A failed read shows as an empty record; the next one tries again.
        let prior = h.prior(id).ok().flatten();
        // The newest Steam name (only a met account has one).
        let name_of = |other: SteamId| {
            h.values(other, history::STEAM_NAME)
                .ok()
                .and_then(|names| names.into_iter().next())
        };
        // The lenders recorded for an account, newest first.
        let lenders_of = |of: SteamId| -> Vec<SteamId> {
            h.values(of, history::LENDER)
                .unwrap_or_default()
                .iter()
                .filter_map(|v| v.parse::<u64>().ok().map(SteamId))
                .collect()
        };
        let mine = lenders_of(id);
        let linked = h
            .group_sources(id)
            .unwrap_or_default()
            .into_iter()
            .map(|(other, source)| Linked {
                id: other,
                name: name_of(other),
                why: link_why(id, &mine, other, &lenders_of(other), source),
            })
            .collect();
        let lender = mine.first().map(|&l| Lender {
            id: l,
            name: name_of(l),
            known: h.prior(l).ok().flatten().is_some(),
        });
        let base = Person {
            invalid_stats: h.counted(id, history::INVALID_STATS).unwrap_or_default(),
            ids_reported: h.counted(id, history::ID_REPORTED).unwrap_or_default(),
            linked,
            lender,
            tag_choices,
            ..Person::default()
        };
        match prior {
            Some(p) => Person {
                steam_names: p.steam_names,
                char_names: p.char_names,
                note: p.note.unwrap_or_default(),
                tags: p.tags,
                ..base
            },
            None => base,
        }
    }

    /// Make sure `id`'s record is at hand and not older than [`KEEP`].
    /// Records older than that are dropped (one still shown is read again
    /// here first), so the cache holds only who is shown.
    pub fn ensure(&mut self, id: SteamId) {
        self.known.retain(|_, (_, at)| at.elapsed() < KEEP);
        match &self.source {
            Source::File(h) => {
                if !self.known.contains_key(&id) {
                    // The tag choices are the same for everyone: read once
                    // per change of the file.
                    let choices = match &self.tag_choices {
                        Some((stamp, choices)) if *stamp == self.stamp => choices.clone(),
                        _ => {
                            let choices = Self::tag_choices(h);
                            self.tag_choices = Some((self.stamp, choices.clone()));
                            choices
                        }
                    };
                    self.known
                        .insert(id, (Self::read(h, id, choices), Instant::now()));
                }
            }
            Source::None(_) => {
                self.known
                    .entry(id)
                    .or_insert_with(|| (Person::default(), Instant::now()));
            }
        }
    }

    /// `id`'s record, if [`People::ensure`] was called for it.
    pub fn get(&self, id: SteamId) -> Option<&Person> {
        self.known.get(&id).map(|(p, _)| p)
    }

    /// Look, at most once every [`CHECK_EVERY`], whether the file changed
    /// elsewhere (the monitor, the command line).
    pub fn tick(&mut self) {
        if self.checked.elapsed() < CHECK_EVERY {
            return;
        }
        self.checked = Instant::now();
        if let Source::File(h) = &mut self.source {
            // A failed check keeps everything as last read.
            if h.refresh().unwrap_or(false) {
                self.stamp += 1;
            }
        }
    }

    /// Whether `id` is on ds3sm's block list (or was just put there).
    pub fn listed(&mut self, id: SteamId) -> bool {
        self.tick();
        self.asked.retain(|_, (_, at)| at.elapsed() < ASKED_FOR);
        let in_file = match &self.source {
            Source::File(h) => h.blocked(id).is_some(),
            Source::None(_) => false,
        };
        match self.asked.get(&id) {
            // The file caught up: nothing to remember any more.
            Some((want, _)) if *want == in_file => {
                self.asked.remove(&id);
                in_file
            }
            Some((want, _)) => *want,
            None => in_file,
        }
    }

    /// The monitor was asked to block (`true`) or unblock `id`.
    pub fn set_listed(&mut self, id: SteamId, listed: bool) {
        self.asked.insert(id, (listed, Instant::now()));
    }

    /// Change the file. Everything read from it is read again afterwards.
    fn write<T>(
        &mut self,
        change: impl FnOnce(&mut History) -> anyhow::Result<T>,
    ) -> Result<T, String> {
        match &mut self.source {
            Source::None(why) => Err(format!("The player history is not available: {why}")),
            Source::File(h) => {
                let done = change(h).map_err(|e| format!("{e:#}"))?;
                self.stamp += 1;
                self.writes += 1;
                self.lists_stamp = None;
                self.suggested_at = None;
                self.known.clear();
                Ok(done)
            }
        }
    }

    /// Set (or with an empty text remove) the note on `id`.
    pub fn set_note(&mut self, id: SteamId, text: &str) -> Result<(), String> {
        self.write(|h| h.set_note(id, text, now_ns()))?;
        self.ensure(id);
        Ok(())
    }

    /// Add a tag to `id`. An unusable tag (empty, too long) is an error.
    pub fn add_tag(&mut self, id: SteamId, tag: &str) -> Result<(), String> {
        self.write(|h| h.add_tag(id, tag, now_ns()).map(|_| ()))?;
        self.ensure(id);
        Ok(())
    }

    pub fn remove_tag(&mut self, id: SteamId, tag: &str) -> Result<(), String> {
        self.write(|h| h.remove_tag(id, tag).map(|_| ()))?;
        self.ensure(id);
        Ok(())
    }

    /// Put `id` on ds3sm's block list here (no monitor is at work).
    pub fn block_now(&mut self, id: SteamId) -> Result<(), String> {
        self.asked.remove(&id);
        self.write(|h| h.add_block(id, "", now_ns()).map(|_| ()))
    }

    /// Take `id` off ds3sm's block list here (no monitor is at work).
    pub fn unblock_now(&mut self, id: SteamId) -> Result<(), String> {
        self.asked.remove(&id);
        self.write(|h| h.remove_block(id).map(|_| ()))
    }

    /// Stop reminding about a temporary block: the Steam block stays as a
    /// normal one (`ds3sm-cli block keep`).
    pub fn keep_temporary(&mut self, id: SteamId) -> Result<(), String> {
        self.write(|h| h.delete_temp_block(id).map(|_| ()))
    }

    pub fn remove_address(&mut self, hash: [u8; 16]) -> Result<(), String> {
        self.write(|h| h.remove_ip_block(&hash).map(|_| ()))
    }

    /// Count `a` and `b` as one person: a block on one covers both.
    pub fn link(&mut self, a: SteamId, b: SteamId) -> Result<(), String> {
        self.write(|h| h.link(a, b, LinkSource::Confirmed).map(|_| ()))?;
        self.drop_suggestion(a, b);
        Ok(())
    }

    /// Take `id` out of its group of linked accounts.
    pub fn unlink(&mut self, id: SteamId) -> Result<(), String> {
        self.write(|h| h.unlink(id).map(|_| ()))
    }

    /// Never suggest linking `a` and `b` again.
    pub fn dismiss(&mut self, a: SteamId, b: SteamId) -> Result<(), String> {
        self.write(|h| h.dismiss(a, b))?;
        self.drop_suggestion(a, b);
        Ok(())
    }

    /// Stop showing the suggestion of `a` and `b` at once; the others are
    /// worked out again and replaced when they arrive.
    fn drop_suggestion(&mut self, a: SteamId, b: SteamId) {
        self.suggestions
            .retain(|s| (s.a, s.b) != (a, b) && (s.a, s.b) != (b, a));
    }

    /// Forget the kept "probably blocked you" mark of `id`.
    pub fn forget_blocked_me(&mut self, id: SteamId) -> Result<(), String> {
        self.write(|h| h.delete_blocked_me(id).map(|_| ()))
    }

    /// Forget every kept "probably blocked you" mark (no monitor is at
    /// work; a monitor is asked with `Command::ClearBlockedMe`).
    pub fn clear_blocked_me(&mut self) -> Result<usize, String> {
        self.write(|h| h.clear_blocked_me())
    }

    fn read_lists(h: &History) -> anyhow::Result<Lists> {
        let addresses = h
            .ip_block_list()?
            .into_iter()
            .map(|b| AddressBlock {
                carriers: h
                    .hash_carriers(&crate::history::hex(&b.hash))
                    .unwrap_or_default(),
                hash: b.hash,
                note: b.note,
                added_ns: b.added_ns,
            })
            .collect();
        Ok(Lists {
            players: h.players()?,
            blocks: h.block_list()?,
            addresses,
            linked: h.linked_blocks(),
            temporary: h
                .temp_blocks()?
                .into_iter()
                .map(|(id, state, reason)| (id, state.stage(), state.since_ns(), reason))
                .collect(),
            blocked_me: h.blocked_me_marks()?,
            index: HashMap::new(),
        }
        .indexed())
    }

    /// Bring [`People::lists`] up to date: read again after a change made
    /// here at once, and after one made elsewhere at most every
    /// [`LISTS_EVERY`]. A failed read keeps the last lists.
    pub fn load_lists(&mut self) {
        self.tick();
        let due = match self.lists_stamp {
            None => true,
            Some(at) => at != self.stamp && self.lists_at.elapsed() >= LISTS_EVERY,
        };
        if due && let Source::File(h) = &self.source {
            if let Ok(lists) = Self::read_lists(h) {
                self.lists = lists;
                self.lists_version += 1;
            }
            self.lists_stamp = Some(self.stamp);
            self.lists_at = Instant::now();
        }
    }

    /// What the Players and Blocks pages list, as last loaded.
    pub fn lists(&self) -> &Lists {
        &self.lists
    }

    /// Changes whenever [`People::lists`] does.
    pub fn lists_version(&self) -> u64 {
        self.lists_version
    }

    /// Pairs of accounts that may be one person, as last worked out.
    pub fn suggestions(&self) -> &[Suggestion] {
        &self.suggestions
    }

    /// Bring [`People::suggestions`] up to date: worked out after a change
    /// made here and at most every [`SUGGEST_EVERY`] otherwise, on a
    /// helper thread with its own handle on the file, never on the caller's
    /// (the window's drawing thread). The last suggestions stay shown until
    /// new ones arrive; the thread calls `wake` then (the window asks for a
    /// frame). One is worked out at a time; one asked for before a change
    /// made here is dropped and asked for again. A history kept in memory,
    /// or no thread to be had, works them out here.
    pub fn load_suggestions(&mut self, wake: impl FnOnce() + Send + 'static) {
        if let Some((asked_at, rx)) = &self.suggesting {
            match rx.try_recv() {
                Ok(got) => {
                    // A failed read keeps the last suggestions.
                    if *asked_at == self.writes
                        && let Ok(list) = got
                    {
                        self.suggestions = list;
                    }
                    self.suggesting = None;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => self.suggesting = None,
            }
        }
        let due = self
            .suggested_at
            .is_none_or(|at| at.elapsed() >= SUGGEST_EVERY);
        let Source::File(h) = &self.source else {
            return;
        };
        if !due {
            return;
        }
        self.suggested_at = Some(Instant::now());
        if let Some(path) = self.path.clone() {
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("gui-suggest".into())
                .spawn(move || {
                    let _ = tx.send(History::open(&path).and_then(|h| h.suggest()));
                    wake();
                });
            if spawned.is_ok() {
                self.suggesting = Some((self.writes, rx));
                return;
            }
        }
        if let Ok(list) = h.suggest() {
            self.suggestions = list;
        }
    }
}

/// Why `other` is linked to `id` (whose recorded lenders are `mine`;
/// `theirs` are `other`'s), from what the history stores: a lent copy
/// between them or from one lender first, else how `other` joined the
/// group.
fn link_why(
    id: SteamId,
    mine: &[SteamId],
    other: SteamId,
    theirs: &[SteamId],
    source: LinkSource,
) -> LinkWhy {
    if mine.contains(&other) {
        LinkWhy::LentTheirCopy
    } else if theirs.contains(&id) {
        LinkWhy::PlaysTheirCopy
    } else if mine.iter().any(|l| theirs.contains(l)) {
        LinkWhy::SameLender
    } else if source == LinkSource::Confirmed {
        LinkWhy::ByYou
    } else {
        LinkWhy::LentCopy
    }
}

/// Shown for a name that is empty or shows nothing at all.
pub const NO_NAME: &str = "(no name)";

/// Characters that take no room and draw nothing (zero-width spaces and
/// joiners, direction marks and overrides, word joiners, the byte order
/// mark, the soft hyphen, variation selectors, tag characters): left out of
/// a shown name, so they cannot turn text around or show as boxes.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Letters that draw nothing but take room (Hangul fillers, the blank
/// Braille pattern), often used for names that look empty: shown as a
/// space.
fn is_filler(c: char) -> bool {
    matches!(
        c,
        '\u{115F}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{FFA0}'
    )
}

/// Combining marks of the blocks used to pile marks on a letter.
fn is_combining(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{0483}'..='\u{0489}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// The most combining marks kept on one letter: enough for any language,
/// not for marks piled up to cover the lines around.
const MARKS_MAX: usize = 2;

/// Whether a name shows nothing: empty, or only spaces, fillers, control
/// and invisible characters.
pub fn is_blank_name(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_whitespace() || c.is_control() || is_invisible(c) || is_filler(c))
}

/// A player's name (Steam or character) as the window shows it; what is
/// stored, searched and copied stays as it is. A blank name is
/// [`NO_NAME`]; a control character (a line break, a tab) or a filler
/// becomes a space, so a row keeps its one line; invisible characters
/// are left out (but for a joiner or non-joiner after a letter of a script
/// that needs it, such as Persian), as are combining marks past
/// [`MARKS_MAX`] on one letter; spaces at either end are trimmed. Any
/// script is kept as it is: what the fonts lack shows as a box, never as a
/// missing row. Right-to-left words (Arabic, Hebrew) are put in the order
/// they are drawn ([`script::for_display`]), so this is for drawing only.
pub fn shown_name(name: &str) -> Cow<'_, str> {
    let clean = clean_name(name);
    match script::for_display(&clean) {
        Cow::Borrowed(_) => clean,
        Cow::Owned(shown) => Cow::Owned(shown),
    }
}

/// [`shown_name`] before the right-to-left order: the cleaned name, in
/// the order of the text.
fn clean_name(name: &str) -> Cow<'_, str> {
    if is_blank_name(name) {
        return Cow::Borrowed(NO_NAME);
    }
    let mut out = String::with_capacity(name.len());
    let mut marks = 0;
    let mut last = None;
    for c in name.chars() {
        let joiner = script::is_joiner(c) && last.is_some_and(script::uses_joiners);
        if is_invisible(c) && !joiner {
            continue;
        }
        if is_combining(c) {
            marks += 1;
            if marks > MARKS_MAX {
                continue;
            }
        } else {
            marks = 0;
        }
        let c = if c.is_control() || is_filler(c) {
            ' '
        } else {
            c
        };
        out.push(c);
        last = Some(c);
    }
    let out = out.trim();
    if out == name {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(out.to_owned())
    }
}

/// The most characters of a name shown where nothing else cuts it to its
/// room (a link, a message).
pub const NAME_MAX: usize = 32;

/// [`shown_name`], cut to [`NAME_MAX`] characters with "…" (cut in the
/// order of the text, before the right-to-left order).
pub fn cut_name(name: &str) -> String {
    let clean = clean_name(name);
    if clean.chars().count() <= NAME_MAX {
        return script::for_display(&clean).into_owned();
    }
    let mut out: String = clean.chars().take(NAME_MAX - 1).collect();
    out.push('…');
    script::for_display(&out).into_owned()
}

/// How long ago `then_ns` was, in words a note can carry ("today",
/// "yesterday", "5 days ago"), or the local date once it is over a month.
pub fn ago(then_ns: i128, now_ns: i128) -> String {
    const DAY_NS: i128 = 86_400 * 1_000_000_000;
    let days = (now_ns - then_ns).max(0) / DAY_NS;
    match days {
        0 => "today".into(),
        1 => "yesterday".into(),
        2..=30 => format!("{days} days ago"),
        _ => {
            let secs = u64::try_from(then_ns.max(0) / 1_000_000_000).unwrap_or(u64::MAX);
            format!("on {}", super::localtime::local_date(secs))
        }
    }
}

/// [`ago`] from now.
pub fn ago_now(then_ns: i128) -> String {
    ago(then_ns, now_ns())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ds3sm-people-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("players.sqlite")
    }

    #[test]
    fn notes_and_tags_are_written_to_the_history_and_read_back() {
        let path = temp("notes");
        let id = SteamId(76561190000000001);
        let mut people = People::open(&path);
        assert!(people.unavailable().is_none());
        people.ensure(id);
        // Nothing known yet; the built-in tags are offered.
        let tags = history::SUGGESTED_TAGS.map(String::from);
        let fresh = Person {
            tag_choices: tags.to_vec(),
            ..Person::default()
        };
        assert_eq!(people.get(id), Some(&fresh));

        people.set_note(id, "  bows first\n").unwrap();
        people.add_tag(id, " Friendly ").unwrap();
        people.add_tag(id, "laggy").unwrap();
        assert!(people.add_tag(id, "   ").is_err());
        let p = people.get(id).unwrap();
        assert_eq!(p.note, "bows first");
        assert_eq!(p.tags, ["friendly", "laggy"]);

        // Another handle on the same file (the monitor, the command line)
        // sees them.
        let other = History::open(&path).unwrap();
        assert_eq!(other.note(id).unwrap().as_deref(), Some("bows first"));
        assert_eq!(other.tags(id).unwrap(), ["friendly", "laggy"]);

        people.remove_tag(id, "laggy").unwrap();
        people.set_note(id, "").unwrap();
        let p = people.get(id).unwrap();
        assert_eq!((p.note.as_str(), p.tags.len()), ("", 1));
        drop((people, other));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_block_asked_for_counts_until_the_file_shows_it() {
        let path = temp("blocks");
        let id = SteamId(76561190000000002);
        let mut people = People::open(&path);
        assert!(!people.listed(id));
        people.set_listed(id, true);
        assert!(people.listed(id));

        // The monitor carries it out through its own handle.
        let mut monitor = History::open(&path).unwrap();
        monitor.add_block(id, "", 1).unwrap();
        people.checked = Instant::now() - CHECK_EVERY;
        assert!(people.listed(id));
        assert!(people.asked.is_empty(), "the file has caught up");

        // And an unblock the same way.
        people.set_listed(id, false);
        assert!(!people.listed(id));
        monitor.remove_block(id).unwrap();
        people.checked = Instant::now() - CHECK_EVERY;
        assert!(!people.listed(id));
        drop((people, monitor));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_lists_follow_what_is_written_here_and_elsewhere() {
        let path = temp("lists");
        let (a, b, c) = (SteamId(11), SteamId(12), SteamId(13));
        let mut people = People::open(&path);
        let lists = |people: &mut People| {
            people.load_lists();
            people.lists().clone()
        };
        assert_eq!(lists(&mut people), Lists::default());

        // The monitor meets two players and keeps a temporary block.
        let mut monitor = History::open(&path).unwrap();
        monitor.begin_session(a, 100).unwrap();
        monitor.begin_session(b, 200).unwrap();
        monitor
            .record(a, crate::history::STEAM_NAME, "Ashen Kestrel", 100)
            .unwrap();
        let on_steam = crate::tempblock::State::OnSteam { seen: 150 };
        monitor.save_temp_block(b, &on_steam, "rude").unwrap();
        monitor.add_ip_block(&[7; 16], "", 160).unwrap();
        // Not looked at again within the same moment.
        assert!(lists(&mut people).players.is_empty());
        people.checked = Instant::now() - CHECK_EVERY;
        people.lists_at = Instant::now() - LISTS_EVERY;
        let version = people.lists_version();
        let now = lists(&mut people);
        assert!(people.lists_version() > version);
        let lists_now = now;
        let ids: Vec<SteamId> = lists_now.players.iter().map(|p| p.steam_id).collect();
        assert_eq!(ids, [b, a], "most recently met first");
        assert_eq!(
            lists_now.players[1].steam_name.as_deref(),
            Some("Ashen Kestrel")
        );
        assert_eq!(
            lists_now.temporary,
            [(b, Stage::OnSteam, 150, "rude".to_owned())]
        );
        assert_eq!(lists_now.addresses.len(), 1);

        // What is written here shows at once.
        people.add_tag(c, "laggy").unwrap();
        people.block_now(a).unwrap();
        people.link(a, c).unwrap();
        let after = lists(&mut people);
        assert_eq!(after.players.len(), 3, "a tagged player is listed unmet");
        assert_eq!(after.blocks.len(), 1);
        assert_eq!(after.linked, [(c, a, false)]);
        assert!(people.listed(a));
        assert!(after.players.iter().all(|p| p.linked == (p.steam_id != b)));

        people.unlink(c).unwrap();
        people.keep_temporary(b).unwrap();
        people.remove_address([7; 16]).unwrap();
        people.unblock_now(a).unwrap();
        let end = lists(&mut people);
        assert!(end.linked.is_empty() && end.temporary.is_empty());
        assert!(end.addresses.is_empty() && end.blocks.is_empty());
        drop((people, monitor));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_name_in_any_script_shows_on_one_line_and_a_blank_one_says_so() {
        let shown = |n: &str| shown_name(n).into_owned();
        // Kept as it is, borrowed: any script, symbols and emoji.
        for name in [
            "Moth Vicar",
            "< blank >",
            "Пепельный рыцарь",
            "灰の騎士",
            "잿빛 기사",
            "محارب",
            "לוחם",
            "हिन्दी",
            "e\u{301}toile",
            "🔥 Ashen 🔥",
            "x",
        ] {
            assert!(
                matches!(shown_name(name), Cow::Borrowed(n) if n == name),
                "{name}"
            );
        }
        // Nothing to show.
        for blank in [
            "",
            "   ",
            "\t\n",
            "\u{200B}\u{200D}",
            "\u{3164}\u{3164}",
            "\u{2800}",
            " \u{FEFF} ",
        ] {
            assert_eq!(shown(blank), NO_NAME, "{blank:?}");
            assert!(is_blank_name(blank));
        }
        assert!(!is_blank_name("a"));
        // One line, whatever the name holds.
        assert_eq!(shown("Moth\nVicar"), "Moth Vicar");
        assert_eq!(shown("Moth\r\n\tVicar"), "Moth   Vicar");
        assert_eq!(shown("  padded  "), "padded");
        // Invisible characters are left out: no turned text, no boxes.
        assert_eq!(shown("\u{202E}rakim"), "rakim");
        assert_eq!(shown("Wr\u{200B}en"), "Wren");
        assert_eq!(shown("\u{2764}\u{FE0F}"), "\u{2764}");
        // A filler between letters is a space.
        assert_eq!(shown("a\u{3164}b"), "a b");
        // Marks piled on a letter: two kept.
        let piled = format!("Z{}a", "\u{0336}\u{0337}\u{0338}\u{0339}".repeat(3));
        assert_eq!(shown(&piled), "Z\u{0336}\u{0337}a");
        assert_eq!(shown("a\u{0301}\u{0302}"), "a\u{0301}\u{0302}");
        // Right-to-left words in the order they are drawn; a non-joiner
        // kept where it chooses letter forms, left out elsewhere.
        assert_eq!(shown("محارب الرماد"), "الرماد محارب");
        assert_eq!(shown("می\u{200C}خواهم"), "می\u{200C}خواهم");
        assert_eq!(shown("a\u{200C}b"), "ab");
        // Cut in the order of the text, then put in order.
        let long = format!("الرماد {}", "ب".repeat(NAME_MAX));
        let cut = cut_name(&long);
        assert_eq!(cut.chars().count(), NAME_MAX);
        assert!(cut.starts_with('…') && cut.ends_with("الرماد"), "{cut}");
        // Cut by characters, never inside one.
        assert_eq!(cut_name("Moth\nVicar"), "Moth Vicar");
        let long = "灰".repeat(NAME_MAX + 5);
        let cut = cut_name(&long);
        assert_eq!(cut.chars().count(), NAME_MAX);
        assert!(cut.ends_with('…'));
        assert_eq!(cut_name(""), NO_NAME);
    }

    /// The suggestions are worked out on a helper thread and shown when
    /// they arrive; ones asked for before a change made here are dropped
    /// and asked for again; a dismissed pair goes at once.
    #[test]
    fn suggestions_arrive_from_a_helper_thread() {
        let path = temp("suggest");
        let (a, b, c) = (SteamId(31), SteamId(32), SteamId(33));
        let monitor = History::open(&path).unwrap();
        for (id, t) in [(a, 1), (b, 2), (c, 3)] {
            monitor.begin_session(id, t).unwrap();
        }
        monitor
            .record(a, history::STEAM_NAME, "Cinder Wake", 1)
            .unwrap();
        monitor
            .record(b, history::STEAM_NAME, "Cinder Wake", 2)
            .unwrap();
        let mut people = People::open(&path);
        let (woke, waited) = mpsc::channel();
        let wake = |woke: &mpsc::Sender<()>| {
            let woke = woke.clone();
            move || {
                let _ = woke.send(());
            }
        };
        let arrived = |waited: &Receiver<()>| {
            waited
                .recv_timeout(Duration::from_secs(10))
                .expect("the helper thread wakes the window");
        };
        let pairs = |people: &People| -> Vec<(SteamId, SteamId)> {
            people.suggestions().iter().map(|s| (s.a, s.b)).collect()
        };

        // Asked for: nothing yet on this thread, then the pair.
        people.load_suggestions(wake(&woke));
        assert!(people.suggesting.is_some());
        assert!(pairs(&people).is_empty());
        arrived(&waited);
        people.load_suggestions(wake(&woke));
        assert_eq!(pairs(&people), [(a, b)]);
        assert!(people.suggesting.is_none());
        // Not asked for again within the minute.
        people.load_suggestions(wake(&woke));
        assert!(people.suggesting.is_none());

        // A change made here while they are worked out: the answer is
        // dropped and they are asked for again.
        people.suggested_at = None;
        people.load_suggestions(wake(&woke));
        arrived(&waited);
        people.add_tag(c, "laggy").unwrap();
        people.load_suggestions(wake(&woke));
        assert!(people.suggesting.is_some(), "asked for again");
        assert_eq!(pairs(&people), [(a, b)], "the last ones stay meanwhile");
        arrived(&waited);
        people.load_suggestions(wake(&woke));
        assert_eq!(pairs(&people), [(a, b)]);

        // Dismissed: gone at once, and not back from the new answer.
        people.dismiss(b, a).unwrap();
        assert!(pairs(&people).is_empty());
        people.load_suggestions(wake(&woke));
        arrived(&waited);
        people.load_suggestions(wake(&woke));
        assert!(pairs(&people).is_empty());
        drop((people, monitor));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_link_says_why_from_the_lenders_first() {
        let (me, other, lender) = (SteamId(1), SteamId(2), SteamId(9));
        let why = |mine: &[SteamId], theirs: &[SteamId], source| {
            link_why(me, mine, other, theirs, source)
        };
        let user = LinkSource::Confirmed;
        assert_eq!(why(&[other], &[], user), LinkWhy::LentTheirCopy);
        assert_eq!(why(&[], &[me], user), LinkWhy::PlaysTheirCopy);
        assert_eq!(why(&[lender], &[lender], user), LinkWhy::SameLender);
        assert_eq!(why(&[], &[], user), LinkWhy::ByYou);
        assert_eq!(why(&[], &[], LinkSource::Lender), LinkWhy::LentCopy);
    }

    #[test]
    fn a_record_names_the_lender_and_says_why_each_account_is_linked() {
        let path = temp("lender");
        let (me, other, lender, mine) = (SteamId(21), SteamId(22), SteamId(29), SteamId(23));
        let mut monitor = History::open(&path).unwrap();
        monitor.begin_session(lender, 1).unwrap();
        monitor
            .record(lender, crate::history::STEAM_NAME, "Brine Abbot", 1)
            .unwrap();
        monitor.note_lender(me, lender, 2).unwrap();
        monitor.note_lender(other, lender, 3).unwrap();
        monitor.link(me, mine, LinkSource::Confirmed).unwrap();
        monitor.add_tag(other, "laggy", 4).unwrap();
        let mut people = People::open(&path);
        people.ensure(me);
        let p = people.get(me).unwrap();
        let l = p.lender.as_ref().unwrap();
        assert_eq!(
            (l.id, l.name.as_deref(), l.known),
            (lender, Some("Brine Abbot"), true)
        );
        let why: Vec<(SteamId, LinkWhy)> = p.linked.iter().map(|k| (k.id, k.why)).collect();
        assert_eq!(
            why,
            [
                (other, LinkWhy::SameLender),
                (mine, LinkWhy::ByYou),
                (lender, LinkWhy::LentTheirCopy),
            ]
        );
        // The tags in use first, then the built-in ones, each once.
        assert_eq!(p.tag_choices[0], "laggy");
        assert_eq!(p.tag_choices.iter().filter(|t| *t == "laggy").count(), 1);
        assert!(p.tag_choices.iter().any(|t| t == "cheater"));
        drop((people, monitor));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn time_since_a_meeting_reads_as_words() {
        const DAY: i128 = 86_400 * 1_000_000_000;
        let now = 20_000 * DAY;
        assert_eq!(ago(now - DAY / 2, now), "today");
        assert_eq!(ago(now - DAY, now), "yesterday");
        assert_eq!(ago(now - 5 * DAY, now), "5 days ago");
        // The date is the PC's own, not UTC's.
        let date = super::super::localtime::local_date(0);
        assert_eq!(ago(0, now), format!("on {date}"));
        let (y, m, d, ..) = super::super::localtime::local(1_800_000_000);
        assert_eq!(
            ago(1_800_000_000 * 1_000_000_000, now + 9_000 * DAY),
            format!("on {y:04}-{m:02}-{d:02}")
        );
        // A clock set back never gives a negative age.
        assert_eq!(ago(now + DAY, now), "today");
    }
}
