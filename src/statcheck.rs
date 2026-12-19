//! Stat check: whether a character's attributes, level, HP, FP and stamina
//! can be what the game itself gives.
//!
//! Pure arithmetic on numbers the game reader already has; nothing here
//! reads or writes anything.
//!
//! # The rules
//!
//! **Level and attributes (certain).** Every starting class begins with
//! attributes that add up to its level plus 89 ([`LEVEL_OFFSET`]), and a
//! level is one point in one attribute, never taken back below the class's
//! start (reallocation keeps the class's values as the floor). So for any
//! real character: the nine attributes add up to level + 89, none is above
//! 99, and at least one class has no starting value above the character's.
//! The attributes the game holds for another player are the levelled ones,
//! without ring bonuses (the sum holds for wearers of the Prisoner's Chain
//! and the +5 attribute rings).
//!
//! **HP, FP and stamina (upper limits).**
//! - maximum FP is the Attunement table's value, whatever is worn;
//! - maximum stamina is the Endurance table's value, with Endurance 5
//!   higher under the Prisoner's Chain (the Ring of Favor's share is not in
//!   the figure the game holds);
//! - maximum HP is the Vigor table's value (Vigor 5 higher under the
//!   chain), times the Life Ring's and the Ring of Favor's shares, times
//!   0.85 under the Dusk Crown Ring, times 1.3 with the ember's power.
//!
//! Only a figure above its limit is reported: lower ones occur. An HP a
//! few percent above the build's own occurs rarely with nothing known to
//! explain it, so HP between the build's and the ember's is a remark
//! ([`Note::sure`] false), never a verdict. The ember's power belongs to
//! hosts and to phantoms summoned from a red sign; white, sunlight and
//! blue phantoms, invaders by orb and covenant defenders do not have it
//! ([`ember_allowed`]).
//!
//! Tables: HP by Vigor and stamina by Endurance from the Fextralife wiki,
//! agreeing with every value measured; FP by Attunement from the wiki
//! where it lists the level and from measured values otherwise.
//! A level with no value takes the next listed one, which can only make
//! the limit more generous.

use crate::itemnames::ID_MASK;

/// Sum of the nine attributes minus the level, for every character.
pub const LEVEL_OFFSET: u32 = 89;
/// The highest value of one attribute.
pub const ATTRIBUTE_MAX: u32 = 99;

/// The attributes' names, in the game's menu order (the order of every
/// `[u32; 9]` here).
pub const NAMES: [&str; 9] = [
    "Vigor",
    "Attunement",
    "Endurance",
    "Vitality",
    "Strength",
    "Dexterity",
    "Intelligence",
    "Faith",
    "Luck",
];

/// The starting classes: name, level, attributes (Fextralife and Wikidot
/// class tables, which agree on every value).
pub const CLASSES: [(&str, u32, [u32; 9]); 10] = [
    ("Knight", 9, [12, 10, 11, 15, 13, 12, 9, 9, 7]),
    ("Mercenary", 8, [11, 12, 11, 10, 10, 16, 10, 8, 9]),
    ("Warrior", 7, [14, 6, 12, 11, 16, 9, 8, 9, 11]),
    ("Herald", 9, [12, 10, 9, 12, 12, 11, 8, 13, 11]),
    ("Thief", 5, [10, 11, 10, 9, 9, 13, 10, 8, 14]),
    ("Assassin", 10, [10, 14, 11, 10, 10, 14, 11, 9, 10]),
    ("Sorcerer", 6, [9, 16, 9, 7, 7, 12, 16, 7, 12]),
    ("Pyromancer", 8, [11, 12, 10, 8, 12, 9, 14, 14, 7]),
    ("Cleric", 7, [10, 14, 9, 7, 12, 8, 7, 16, 13]),
    ("Deprived", 1, [10, 10, 10, 10, 10, 10, 10, 10, 10]),
];

/// Maximum HP at Vigor 9 (measured) to 99 (wiki).
const HP_FROM_9: [u16; 91] = [
    381, 403, 427, 454, 483, 515, 550, 594, 638, 681, 723, 764, 804, 842, 879, 914, 947, 977, 1000,
    1019, 1038, 1056, 1074, 1092, 1109, 1125, 1141, 1157, 1172, 1186, 1200, 1213, 1226, 1238, 1249,
    1260, 1269, 1278, 1285, 1292, 1297, 1300, 1302, 1304, 1307, 1309, 1312, 1314, 1316, 1319, 1321,
    1323, 1326, 1328, 1330, 1333, 1335, 1337, 1340, 1342, 1344, 1346, 1348, 1351, 1353, 1355, 1357,
    1359, 1361, 1363, 1365, 1367, 1369, 1371, 1373, 1375, 1377, 1379, 1381, 1383, 1385, 1386, 1388,
    1390, 1391, 1393, 1395, 1396, 1397, 1399, 1400,
];

/// Maximum FP by Attunement, the levels known: 6 to 9, 36, 40, 43 and 45
/// measured, the rest from the wiki.
const FP: [(u32, u16); 40] = [
    (6, 72),
    (7, 77),
    (8, 82),
    (9, 87),
    (10, 93),
    (11, 98),
    (12, 103),
    (13, 109),
    (14, 114),
    (15, 120),
    (16, 124),
    (17, 130),
    (18, 136),
    (19, 143),
    (20, 150),
    (21, 157),
    (22, 165),
    (23, 173),
    (24, 181),
    (25, 189),
    (26, 198),
    (27, 206),
    (28, 215),
    (29, 224),
    (30, 233),
    (31, 242),
    (32, 251),
    (33, 260),
    (34, 270),
    (35, 280),
    (36, 283),
    (40, 296),
    (43, 305),
    (45, 312),
    (50, 324),
    (60, 350),
    (70, 377),
    (80, 404),
    (90, 430),
    (99, 450),
];

/// Maximum stamina at Endurance 9 to 40 (wiki; measured the same).
const STAMINA_FROM_9: [u16; 32] = [
    92, 94, 95, 97, 98, 100, 102, 104, 106, 108, 110, 112, 114, 116, 118, 120, 122, 125, 127, 129,
    132, 134, 136, 139, 141, 144, 146, 149, 152, 154, 157, 160,
];

/// Rings by the game's item number.
const LIFE_RING: u32 = 20000;
const RING_OF_FAVOR: u32 = 20030;
const DUSK_CROWN_RING: u32 = 20300;
const PRISONERS_CHAIN: u32 = 20550;

/// The ember's share of maximum HP.
const EMBER: f64 = 1.3;
/// How far a figure may be from the reckoned one and still count as it:
/// the game rounds at steps this does not copy.
const SLACK: f64 = 0.01;
const SLACK_POINTS: f64 = 2.0;

/// What the check looks at: one character as the game holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input {
    pub level: u32,
    /// In the order of [`NAMES`].
    pub attributes: [u32; 9],
    pub max_hp: u32,
    pub max_fp: u32,
    pub max_stamina: u32,
    pub rings: [u32; 4],
    /// The game's team type and invasion type (who the player is in the
    /// world).
    pub team: u32,
    pub invade: u8,
}

impl Input {
    /// What the game holds for a player in the session.
    pub fn of(p: &crate::game::SessionPlayer) -> Self {
        let d = &p.data;
        let a = &d.attributes;
        Input {
            level: d.soul_level,
            attributes: [
                a.vigor,
                a.attunement,
                a.endurance,
                a.vitality,
                a.strength,
                a.dexterity,
                a.intelligence,
                a.faith,
                a.luck,
            ],
            max_hp: d.max_hp,
            max_fp: d.max_fp,
            max_stamina: d.max_stamina,
            rings: d.equipment.rings,
            team: p.team_type,
            invade: d.invade_type,
        }
    }
}

/// What the player history keeps about a character whose attributes can't
/// be real (`history::INVALID_STATS`): the level shown, the level the
/// attributes add up to, and the attributes in menu order. `None` for
/// attributes the rules allow (HP, FP and stamina are not kept: a remark
/// on them can be a role read a moment early).
/// Asked every poll for every player: nothing is built for attributes the
/// rules allow ([`attributes_invalid`]).
pub fn mark(c: &Input) -> Option<String> {
    if !attributes_invalid(&c.attributes, c.level) {
        return None;
    }
    let real = real_level(&c.attributes);
    let a = c.attributes.map(|v| v.to_string()).join("/");
    Some(format!(
        "level {} shown, {real} by the attributes {a}",
        c.level
    ))
}

/// Which figure a remark is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteKind {
    /// HP as with the ember's power, where the player's role has none.
    EmberedHp,
    HighHp,
    HighFp,
    HighStamina,
}

impl NoteKind {
    /// A badge's words.
    pub fn label(self) -> &'static str {
        match self {
            NoteKind::EmberedHp => "embered HP",
            NoteKind::HighHp => "high HP",
            NoteKind::HighFp => "high FP",
            NoteKind::HighStamina => "high stamina",
        }
    }
}

/// A remark on HP, FP or stamina.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub kind: NoteKind,
    pub text: String,
    /// Nothing the game gives explains the figure. False: a few percent
    /// over, which honest players' first readings showed too.
    pub sure: bool,
}

/// What the check found. Empty ([`Report::clean`]) for a character the
/// game's own rules allow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Why the attributes can't be real, one sentence each. Certain.
    pub invalid: Vec<String>,
    /// The level the attributes add up to, when it is not the level shown.
    pub real_level: Option<u32>,
    pub notes: Vec<Note>,
}

#[cfg(test)]
impl Report {
    pub fn clean(&self) -> bool {
        self.invalid.is_empty() && self.notes.is_empty()
    }

    /// How many levels the attributes are above the level shown.
    pub fn levels_over(&self, shown: u32) -> Option<u32> {
        self.real_level
            .and_then(|real| real.checked_sub(shown))
            .filter(|n| *n > 0)
    }
}

/// Whether a player in this role can have the ember's power: the host
/// (hollow or not) and phantoms summoned from a red sign (the game's
/// invasion types 2, 15 and 16; an invader by orb is 3).
pub fn ember_allowed(team: u32, invade: u8) -> bool {
    matches!(team, 1 | 4) || matches!(invade, 2 | 15 | 16)
}

/// Maximum HP at `vigor` (above 99 counts as 99; below 9 as 9).
fn hp_at(vigor: u32) -> f64 {
    let i = vigor.clamp(9, ATTRIBUTE_MAX) - 9;
    f64::from(HP_FROM_9[i as usize])
}

/// The most FP `attunement` gives: the value of the first listed level at
/// or above it.
fn fp_at(attunement: u32) -> u32 {
    let level = attunement.min(ATTRIBUTE_MAX);
    FP.iter()
        .find(|(l, _)| *l >= level)
        .map_or(u32::from(u16::MAX), |(_, fp)| u32::from(*fp))
}

/// The most stamina `endurance` gives. Above 40 the game adds 10 points
/// over the 59 levels to 99; rounded up here.
fn stamina_at(endurance: u32) -> u32 {
    let e = endurance.clamp(9, ATTRIBUTE_MAX);
    if e <= 40 {
        u32::from(STAMINA_FROM_9[(e - 9) as usize])
    } else {
        160 + ((e - 40) * 10).div_ceil(59)
    }
}

/// A ring's share of maximum HP (1.0: none).
fn hp_share(ring: u32) -> f64 {
    match ring {
        r if (LIFE_RING..LIFE_RING + 4).contains(&r) => 1.07 + f64::from(r - LIFE_RING) * 0.01,
        r if (RING_OF_FAVOR..RING_OF_FAVOR + 4).contains(&r) => {
            [1.03, 1.045, 1.05, 1.06][(r - RING_OF_FAVOR) as usize]
        }
        DUSK_CROWN_RING => 0.85,
        _ => 1.0,
    }
}

/// What a build gives by the tables: maximum HP with its rings and without
/// the ember's power, maximum FP, maximum stamina.
#[allow(dead_code)]
pub fn figures(attributes: &[u32; 9], rings: &[u32; 4]) -> (u32, u32, u32) {
    let rings = rings.map(|r| r & ID_MASK);
    let chain = if rings.contains(&PRISONERS_CHAIN) {
        5
    } else {
        0
    };
    let hp = rings
        .iter()
        .fold(hp_at(attributes[0] + chain), |hp, r| hp * hp_share(*r));
    (
        hp as u32,
        fp_at(attributes[1]),
        stamina_at(attributes[2] + chain),
    )
}

/// The level the attributes add up to.
fn real_level(a: &[u32; 9]) -> u32 {
    a.iter()
        .fold(0u32, |s, v| s.saturating_add(*v))
        .saturating_sub(LEVEL_OFFSET)
}

/// Whether some starting class allows the attributes (each at least the
/// class's start).
fn fits_a_class(a: &[u32; 9]) -> bool {
    CLASSES
        .iter()
        .any(|(_, _, base)| a.iter().zip(base).all(|(v, b)| v >= b))
}

/// Whether the attributes can't be real at level `level`: what
/// [`check`] lists in [`Report::invalid`], with no text built.
fn attributes_invalid(a: &[u32; 9], level: u32) -> bool {
    a.iter().any(|v| *v > ATTRIBUTE_MAX) || real_level(a) != level || !fits_a_class(a)
}

/// Check one character.
pub fn check(c: &Input) -> Report {
    let mut report = Report::default();
    let a = &c.attributes;

    // --- Level and attributes ---
    for (name, v) in NAMES.iter().zip(a) {
        if *v > ATTRIBUTE_MAX {
            report.invalid.push(format!(
                "{name} {v} is above the game's limit of {ATTRIBUTE_MAX}."
            ));
        }
    }
    let real = real_level(a);
    if real != c.level {
        report.real_level = Some(real);
        let words = match real.checked_sub(c.level) {
            Some(1) => "1 level more than".to_owned(),
            Some(over) => format!("{over} levels more than"),
            None if c.level - real == 1 => "1 level less than".to_owned(),
            None => format!("{} levels less than", c.level - real),
        };
        report.invalid.push(format!(
            "The attributes add up to level {real}, {words} the level shown ({}).",
            c.level
        ));
    }
    if !fits_a_class(a) {
        // An attribute no class starts so low in says it alone.
        let mut lowest = [u32::MAX; 9];
        for (_, _, base) in &CLASSES {
            for (low, b) in lowest.iter_mut().zip(base) {
                *low = (*low).min(*b);
            }
        }
        let under: Vec<String> = NAMES
            .iter()
            .zip(a)
            .zip(lowest)
            .filter(|((_, v), low)| *v < low)
            .map(|((name, v), low)| format!("{name} {v} (lowest start {low})"))
            .collect();
        if under.is_empty() {
            // Else the class the character is nearest to.
            let nearest = CLASSES.iter().min_by_key(|(_, _, base)| {
                a.iter()
                    .zip(base)
                    .map(|(v, b)| b.saturating_sub(*v))
                    .sum::<u32>()
            });
            if let Some((class, _, base)) = nearest {
                let short: Vec<String> = NAMES
                    .iter()
                    .zip(a)
                    .zip(base)
                    .filter(|((_, v), b)| v < b)
                    .map(|((name, v), b)| format!("{name} {v} under its {b}"))
                    .collect();
                report.invalid.push(format!(
                    "No starting class allows these attributes (nearest: {class}, with {}).",
                    short.join(", ")
                ));
            }
        } else {
            report
                .invalid
                .push(format!("Below every starting class: {}.", under.join(", ")));
        }
    }

    // --- HP, FP, stamina ---
    let rings = c.rings.map(|r| r & ID_MASK);
    let chain = if rings.contains(&PRISONERS_CHAIN) {
        5
    } else {
        0
    };
    let build_hp = rings
        .iter()
        .fold(hp_at(a[0].saturating_add(chain)), |hp, r| hp * hp_share(*r));
    let max_hp = f64::from(c.max_hp);
    let embered_hp = build_hp * EMBER;
    let allowed = ember_allowed(c.team, c.invade);
    if max_hp > embered_hp * (1.0 + SLACK) + SLACK_POINTS {
        report.notes.push(Note {
            kind: NoteKind::HighHp,
            text: format!(
                "Maximum HP {} is above the {:.0} this build reaches with its rings and the \
                 ember's power.",
                c.max_hp, embered_hp
            ),
            sure: true,
        });
    } else if !allowed && max_hp >= embered_hp * (1.0 - SLACK) - SLACK_POINTS {
        report.notes.push(Note {
            kind: NoteKind::EmberedHp,
            text: format!(
                "Maximum HP {} is this build's {:.0} with the ember's 30 %. Only a host or a \
                 phantom summoned from a red sign has the ember's power.",
                c.max_hp, build_hp
            ),
            sure: true,
        });
    } else if !allowed && max_hp > build_hp * (1.0 + SLACK) + SLACK_POINTS {
        report.notes.push(Note {
            kind: NoteKind::HighHp,
            text: format!(
                "Maximum HP {} is above the {:.0} this build gives with its rings. A small \
                 difference can have causes ds3sm doesn't know.",
                c.max_hp, build_hp
            ),
            sure: false,
        });
    }
    let fp = fp_at(a[1]);
    if c.max_fp > fp {
        report.notes.push(Note {
            kind: NoteKind::HighFp,
            text: format!(
                "Maximum FP {} is above the {fp} that Attunement {} gives.",
                c.max_fp, a[1]
            ),
            sure: true,
        });
    }
    let stamina = stamina_at(a[2].saturating_add(chain));
    if c.max_stamina > stamina {
        report.notes.push(Note {
            kind: NoteKind::HighStamina,
            text: format!(
                "Maximum stamina {} is above the {stamina} that Endurance {} gives{}.",
                c.max_stamina,
                a[2],
                if chain > 0 {
                    " with the Prisoner's Chain"
                } else {
                    ""
                }
            ),
            sure: true,
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A white phantom, level 120, nothing worn that changes a figure.
    fn honest() -> Input {
        // Knight's start plus 111 levels.
        let attributes = [40, 10, 40, 15, 40, 40, 9, 9, 6 + 1];
        let mut c = Input {
            level: 0,
            attributes,
            max_hp: 1213,
            max_fp: 93,
            max_stamina: 160,
            rings: [0; 4],
            team: 2,
            invade: 1,
        };
        c.level = attributes.iter().sum::<u32>() - LEVEL_OFFSET;
        c
    }

    #[test]
    fn the_quick_test_agrees_with_the_full_check() {
        let mut inputs = vec![honest()];
        for i in 0..9 {
            for v in [0, 1, 5, 99, 100, u32::MAX] {
                let mut c = honest();
                c.attributes[i] = v;
                inputs.push(c);
                let mut c = honest();
                c.attributes[i] = v;
                c.level = real_level(&c.attributes);
                inputs.push(c);
            }
        }
        for c in &inputs {
            assert_eq!(
                attributes_invalid(&c.attributes, c.level),
                !check(c).invalid.is_empty(),
                "{c:?}"
            );
            assert_eq!(mark(c).is_some(), !check(c).invalid.is_empty(), "{c:?}");
        }
        // Garbage attributes do not overflow.
        let mut c = honest();
        c.attributes = [u32::MAX; 9];
        assert!(mark(&c).is_some());
    }

    #[test]
    fn the_history_keeps_the_numbers_of_invalid_attributes_only() {
        assert_eq!(mark(&honest()), None);
        // HP alone is not kept.
        let mut c = honest();
        c.max_hp = 3000;
        assert!(!check(&c).notes.is_empty());
        assert_eq!(mark(&c), None);
        let mut c = honest();
        c.level = 80;
        assert_eq!(
            mark(&c).as_deref(),
            Some("level 80 shown, 121 by the attributes 40/10/40/15/40/40/9/9/7")
        );
    }

    #[test]
    fn every_class_starts_at_its_level_plus_the_offset() {
        for (name, level, attributes) in CLASSES {
            assert_eq!(
                attributes.iter().sum::<u32>(),
                level + LEVEL_OFFSET,
                "{name}"
            );
            let c = Input {
                level,
                attributes,
                max_hp: 0,
                max_fp: 0,
                max_stamina: 0,
                rings: [0; 4],
                team: 2,
                invade: 1,
            };
            assert!(check(&c).clean(), "{name}");
        }
    }

    #[test]
    fn an_honest_character_is_clean() {
        assert_eq!(check(&honest()), Report::default());
    }

    #[test]
    fn attributes_that_do_not_add_up_give_the_real_level() {
        let mut c = honest();
        c.level -= 31;
        let r = check(&c);
        assert_eq!(r.real_level, Some(c.level + 31));
        assert_eq!(r.levels_over(c.level), Some(31));
        assert_eq!(r.invalid.len(), 1);
        assert!(r.invalid[0].contains("31 levels more than the level shown"));
        // A level above what the attributes give is as impossible.
        c.level += 40;
        let r = check(&c);
        assert_eq!(r.levels_over(c.level), None);
        assert!(r.invalid[0].contains("9 levels less than"));
    }

    #[test]
    fn attributes_below_every_class_are_named() {
        // A character below every class's start: the sum holds.
        let c = Input {
            level: 139,
            attributes: [39, 10, 28, 19, 1, 40, 45, 45, 1],
            max_hp: 0,
            max_fp: 0,
            max_stamina: 0,
            rings: [0; 4],
            team: 2,
            invade: 1,
        };
        let r = check(&c);
        assert_eq!(r.real_level, None);
        assert_eq!(
            r.invalid,
            ["Below every starting class: Strength 1 (lowest start 7), Luck 1 (lowest start 7)."]
        );
    }

    #[test]
    fn a_mix_no_single_class_allows_names_the_nearest() {
        // Each value is some class's start, but no class has them all:
        // Attunement 6 is the Warrior's, whose Strength starts at 16.
        let mut attributes = [14, 6, 12, 11, 10, 9, 8, 9, 11];
        attributes[8] += 6;
        let c = Input {
            level: attributes.iter().sum::<u32>() - LEVEL_OFFSET,
            attributes,
            max_hp: 0,
            max_fp: 0,
            max_stamina: 0,
            rings: [0; 4],
            team: 2,
            invade: 1,
        };
        let r = check(&c);
        assert_eq!(
            r.invalid,
            [
                "No starting class allows these attributes (nearest: Warrior, with Strength 10 \
              under its 16)."
            ]
        );
    }

    #[test]
    fn an_attribute_over_99_is_invalid() {
        let mut c = honest();
        c.attributes[4] = 120;
        c.level += 80;
        let r = check(&c);
        assert_eq!(r.invalid, ["Strength 120 is above the game's limit of 99."]);
    }

    #[test]
    fn rings_and_the_chain_raise_the_hp_limit() {
        let mut c = honest();
        // Vigor 40 with the chain is 45 (1269); Life Ring+3 and Ring of
        // Favor+3 on top: 1479 measured.
        c.rings = [PRISONERS_CHAIN, LIFE_RING + 3, RING_OF_FAVOR + 3, 0];
        c.max_hp = 1479;
        assert!(check(&c).clean());
        // The same figure without the rings is over.
        c.rings = [0; 4];
        let r = check(&c);
        assert_eq!(r.notes.len(), 1);
        assert_eq!(
            (r.notes[0].kind, r.notes[0].sure),
            (NoteKind::HighHp, false)
        );
    }

    #[test]
    fn ember_hp_is_remarked_only_where_the_role_has_none() {
        let mut c = honest();
        c.max_hp = 1576; // 1213 with the ember, as measured on hosts.
        let r = check(&c);
        assert_eq!(r.notes.len(), 1);
        assert_eq!(
            (r.notes[0].kind, r.notes[0].sure),
            (NoteKind::EmberedHp, true)
        );
        assert!(r.invalid.is_empty());
        // A host, a hollow host and a red-sign phantom may have it.
        for (team, invade) in [(1, 0), (4, 0), (16, 2), (32, 16)] {
            c.team = team;
            c.invade = invade;
            assert!(check(&c).clean(), "team {team} invade {invade}");
        }
        // An invader by orb and a covenant defender may not.
        for (team, invade) in [(16, 3), (18, 10), (17, 9)] {
            c.team = team;
            c.invade = invade;
            assert_eq!(check(&c).notes[0].kind, NoteKind::EmberedHp);
        }
    }

    #[test]
    fn hp_above_the_ember_is_sure_for_everyone() {
        let mut c = honest();
        c.team = 1;
        c.invade = 0;
        c.max_hp = 2400;
        let r = check(&c);
        assert_eq!(r.notes.len(), 1);
        assert_eq!((r.notes[0].kind, r.notes[0].sure), (NoteKind::HighHp, true));
    }

    #[test]
    fn hp_below_the_build_is_never_remarked() {
        let mut c = honest();
        c.max_hp = 975;
        assert!(check(&c).clean());
        c.rings[0] = DUSK_CROWN_RING;
        c.max_hp = 1031; // 1213 x 0.85
        assert!(check(&c).clean());
    }

    #[test]
    fn fp_and_stamina_follow_their_attributes() {
        let mut c = honest();
        c.max_fp = 94;
        c.max_stamina = 161;
        let kinds: Vec<NoteKind> = check(&c).notes.iter().map(|n| n.kind).collect();
        assert_eq!(kinds, [NoteKind::HighFp, NoteKind::HighStamina]);
        // The chain adds 5 Endurance: 30 gives 134, 146 with it.
        let mut c = honest();
        c.attributes[2] = 30;
        c.level -= 10;
        c.max_stamina = 146;
        assert_eq!(check(&c).notes[0].kind, NoteKind::HighStamina);
        c.rings[3] = PRISONERS_CHAIN;
        // (the chain also raises the HP limit, so HP stays fine)
        assert!(check(&c).clean());
    }

    #[test]
    fn the_tables_hold_the_measured_values() {
        assert_eq!(
            (hp_at(9), hp_at(27), hp_at(50), hp_at(99), hp_at(140)),
            (381.0, 1000.0, 1300.0, 1400.0, 1400.0)
        );
        assert_eq!(
            (fp_at(6), fp_at(14), fp_at(40), fp_at(99)),
            (72, 114, 296, 450)
        );
        // A level the table lacks takes the next listed one.
        assert_eq!((fp_at(37), fp_at(1), fp_at(200)), (296, 72, 450));
        assert_eq!(
            (
                stamina_at(10),
                stamina_at(40),
                stamina_at(46),
                stamina_at(99)
            ),
            (94, 160, 162, 170)
        );
        // Each table rises with its attribute.
        assert!(HP_FROM_9.windows(2).all(|w| w[0] < w[1]));
        assert!(STAMINA_FROM_9.windows(2).all(|w| w[0] <= w[1]));
        assert!(FP.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1));
    }
}
