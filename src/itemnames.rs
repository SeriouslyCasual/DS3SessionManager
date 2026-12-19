//! Item names for the game's item IDs (`game` feature).
//!
//! # Where the names come from
//!
//! `src/ds3_items.tsv` holds the names from the game's own text tables,
//! one `kind<TAB>id<TAB>name` line per item. The file is compiled into the
//! program with `include_str!`, parsed once into a sorted list and
//! searched with binary search. An ID the file does not name gives `None`,
//! and callers keep showing the raw ID.
//!
//! # Item ID rules
//!
//! - The top four bits are a category tag (0x1 armour, 0x2 ring, 0x4 good,
//!   0x0 weapon), so every lookup masks with [`ID_MASK`].
//! - A weapon ID packs the upgrade level in its last two digits: the name
//!   belongs to `id - id % 100` (base weapon plus infusion, e.g. "Fire
//!   Longsword") and the level is shown as "+N".

use std::sync::OnceLock;

/// Clears the category tag in an item ID's top four bits.
pub const ID_MASK: u32 = 0x0FFF_FFFF;

/// The four item kinds the game names separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Good,
    Weapon,
    Armor,
    Ring,
}

impl Kind {
    /// The kind as written in the TSV file.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "good" => Some(Self::Good),
            "weapon" => Some(Self::Weapon),
            "armor" => Some(Self::Armor),
            "ring" => Some(Self::Ring),
            _ => None,
        }
    }
}

/// A sorted name list. Names borrow from the parsed text (for the embedded
/// file that is `'static`, so lookups return `&'static str`).
#[derive(Default)]
pub struct Table<'a> {
    rows: Vec<(Kind, u32, &'a str)>,
}

impl<'a> Table<'a> {
    /// Parse `kind<TAB>id<TAB>name` lines. Blank lines, `#` comments,
    /// unknown kinds and malformed lines are skipped; for a repeated
    /// (kind, id) the first line wins.
    pub fn parse(text: &'a str) -> Self {
        let mut rows: Vec<(Kind, u32, &str)> = text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .filter_map(|l| {
                let mut f = l.splitn(3, '\t');
                let kind = Kind::from_tag(f.next()?.trim())?;
                let id = f.next()?.trim().parse().ok()?;
                let name = f.next()?.trim();
                (!name.is_empty()).then_some((kind, id, name))
            })
            .collect();
        // A stable sort keeps file order among equal keys, so `dedup` keeps
        // the first line of each (kind, id).
        rows.sort_by_key(|&(k, id, _)| (k, id));
        rows.dedup_by_key(|r| (r.0, r.1));
        Self { rows }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// The name of `id` (masked) of this kind.
    pub fn name(&self, kind: Kind, id: u32) -> Option<&'a str> {
        let key = (kind, id & ID_MASK);
        self.rows
            .binary_search_by_key(&key, |&(k, i, _)| (k, i))
            .ok()
            .map(|i| self.rows[i].2)
    }

    /// A weapon's full name: the base-with-infusion name plus "+N". If only
    /// the un-infused base is named, the infusion is put in front the way
    /// the raw form names it ("Fire Longsword+3"). `None` when nothing is
    /// named or the ID isn't a weapon ID (level above 10, unknown infusion).
    pub fn weapon(&self, id: u32) -> Option<String> {
        let id = id & ID_MASK;
        let (base, infusion, level) = crate::game::weapon_parts(id)?;
        let plus = |name: &str| match level {
            0 => name.to_string(),
            n => format!("{name}+{n}"),
        };
        if let Some(name) = self.name(Kind::Weapon, id - level) {
            return Some(plus(name));
        }
        let infusion = infusion.filter(|s| !s.is_empty())?;
        let base = self.name(Kind::Weapon, base)?;
        Some(plus(&format!("{infusion} {base}")))
    }
}

/// The names compiled into this build (`src/ds3_items.tsv`), parsed on
/// first use.
pub fn table() -> &'static Table<'static> {
    static TABLE: OnceLock<Table<'static>> = OnceLock::new();
    TABLE.get_or_init(|| Table::parse(include_str!("ds3_items.tsv")))
}

/// A weapon's name with its upgrade level, e.g. "Longsword+5".
pub fn weapon(id: u32) -> Option<String> {
    table().weapon(id)
}

pub fn armor(id: u32) -> Option<&'static str> {
    table().name(Kind::Armor, id)
}

pub fn ring(id: u32) -> Option<&'static str> {
    table().name(Kind::Ring, id)
}

pub fn good(id: u32) -> Option<&'static str> {
    table().name(Kind::Good, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: &str = "# kind\tid\tname\n\
        weapon\t2000000\tKnight Sword\n\
        weapon\t2000600\tFlame Knight Sword\n\
        weapon\t110000\tBare Hands\n\
        armor\t21000000\tTest Helm\n\
        ring\t20010\tTest Ring+1\n\
        good\t117\tTest Sign\n\
        good\t117\tSecond Line Loses\n\
        bogus\t1\tUnknown Kind\n\
        weapon\tnot-a-number\tBad\n\
        ring\t20011\t\n";

    #[test]
    fn the_table_parses_sorts_and_skips_bad_lines() {
        let t = Table::parse(NAMES);
        assert_eq!(t.len(), 6);
        assert_eq!(t.name(Kind::Good, 117), Some("Test Sign"));
        assert_eq!(t.name(Kind::Ring, 20010), Some("Test Ring+1"));
        assert_eq!(t.name(Kind::Ring, 20011), None);
        // Same number, other kind: not found.
        assert_eq!(t.name(Kind::Armor, 117), None);
    }

    #[test]
    fn category_tags_are_masked() {
        let t = Table::parse(NAMES);
        assert_eq!(
            t.name(Kind::Armor, 0x1000_0000 | 21_000_000),
            Some("Test Helm")
        );
        assert_eq!(t.name(Kind::Ring, 0x2000_0000 | 20010), Some("Test Ring+1"));
        assert_eq!(t.name(Kind::Good, 0x4000_0000 | 117), Some("Test Sign"));
    }

    #[test]
    fn weapons_get_their_level_and_infusion() {
        let t = Table::parse(NAMES);
        assert_eq!(t.weapon(2_000_000).as_deref(), Some("Knight Sword"));
        assert_eq!(t.weapon(2_000_005).as_deref(), Some("Knight Sword+5"));
        // The infused ID has its own name.
        assert_eq!(
            t.weapon(2_000_610).as_deref(),
            Some("Flame Knight Sword+10")
        );
        // No name for the Heavy (100) ID: the base name with the infusion.
        assert_eq!(t.weapon(2_000_103).as_deref(), Some("Heavy Knight Sword+3"));
        // Not a weapon ID, unknown infusion, unknown weapon.
        assert_eq!(t.weapon(2_000_055), None);
        assert_eq!(t.weapon(2_001_600), None);
        assert_eq!(t.weapon(3_000_000), None);
    }

    #[test]
    fn the_embedded_file_parses() {
        // Must never panic.
        let t = table();
        assert!(t.rows.iter().all(|r| !r.2.is_empty()));
    }
}
