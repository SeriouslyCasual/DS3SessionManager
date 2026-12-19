//! Right-to-left names (Arabic, Persian, Urdu, Hebrew) in the window's
//! left-to-right lines: the order of their words.
//!
//! egui 0.38 shapes text with harfrust, one run of one font at a time.
//! Inside a run that is all it takes: Arabic letters join (with the
//! lam-alef ligatures), Indic letters form their conjuncts and vowel signs
//! move to their place, and a run of a right-to-left script is drawn right
//! to left. What egui does not do is order the runs: they follow each other
//! left to right in the order of the text. A space comes from another font
//! (Inter) than Arabic or Hebrew letters (Segoe UI), so every word of a
//! right-to-left name is a run of its own, and a name of two words would
//! show its first word on the left.
//!
//! [`for_display`] puts the text in the order its pieces must be drawn
//! left to right, a simplified form of the Unicode bidirectional algorithm:
//!
//! - the line's direction is that of its first strong character (an Arabic
//!   or Hebrew letter: right to left; any other letter: left to right;
//!   none: left to right);
//! - a sequence of right-to-left characters (letters, their marks and
//!   digits, Arabic punctuation, the zero-width joiner and non-joiner) is
//!   one piece, kept in the order of the
//!   text: egui draws it right to left itself. Arabic-Indic digits in it are
//!   turned around first, because egui turns the whole run around, digits
//!   included, and digits read left to right;
//! - every other character (with the combining marks after it) is a piece
//!   of its own: a letter is left to right; a digit (0–9) left to right
//!   inside its number but placed like a right-to-left character after
//!   right-to-left text; spaces and punctuation take the direction of the
//!   pieces on both sides when they agree, else the line's; a sign inside a
//!   number ("1.5", "10-2") and a currency or percent sign next to one go
//!   with the number;
//! - the pieces are then ordered by their levels as the algorithm's rule L2
//!   does, and a bracket in a right-to-left stretch is mirrored.
//!
//! It does not do: explicit embeddings, overrides and isolates (the shown
//! name has none: `people::shown_name` leaves those characters out),
//! bracket pairs (rule N0), the Arabic-letter rules for digits and
//! separators beyond the above, nor lines that wrap (a name is one line).
//! It changes only what is drawn: nothing stored, searched or copied goes
//! through it.

use std::borrow::Cow;

/// `text` in the order its pieces are drawn left to right; borrowed and
/// untouched when it holds no right-to-left character or needs no change.
pub fn for_display(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.chars().any(is_rtl) {
        return Cow::Borrowed(text);
    }
    let mut pieces = pieces(text);
    let base = paragraph_level(&pieces);
    resolve(&mut pieces, base);
    let mut out = String::with_capacity(text.len());
    for i in visual_order(&pieces) {
        push_piece(&mut out, text, &pieces[i]);
    }
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// The direction class of a piece (the algorithm's bidirectional types,
/// fewer of them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// Left to right.
    L,
    /// Right to left.
    R,
    /// A digit 0–9 (European number).
    En,
    /// Arabic-Indic digits alone (Arabic number).
    An,
    /// A plus or minus sign (number separator).
    Es,
    /// A comma, full stop, colon, slash (common number separator).
    Cs,
    /// A currency, percent or degree sign (number terminator).
    Et,
    /// Anything else: spaces, punctuation, symbols.
    N,
}

/// One piece of the text: a right-to-left stretch, or one character with
/// the combining marks after it. Byte range in the text.
#[derive(Clone, Copy, Debug)]
struct Piece {
    start: usize,
    end: usize,
    class: Class,
    rtl_run: bool,
    level: u8,
}

/// Characters of the right-to-left scripts: Hebrew, Arabic (with its
/// supplements, extensions and presentation forms), Syriac, Thaana, N'Ko,
/// Samaritan, Mandaic and the historic ones of the supplementary planes.
fn is_rtl(c: char) -> bool {
    matches!(
        c,
        '\u{0590}'..='\u{08FF}'
            | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFF}'
            | '\u{10800}'..='\u{10FFF}'
            | '\u{1E800}'..='\u{1EFFF}'
    ) && c != '\u{FEFF}'
}

/// Arabic-Indic and Extended Arabic-Indic (Persian, Urdu) digits.
fn is_rtl_digit(c: char) -> bool {
    matches!(c, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}')
}

/// Combining marks that belong to the character before them (outside the
/// right-to-left blocks, whose marks are in their piece anyway).
fn is_mark(c: char) -> bool {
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

/// The zero-width non-joiner and joiner: inside a word they choose its
/// letters' forms, and egui keeps them in the word's run.
pub fn is_joiner(c: char) -> bool {
    matches!(c, '\u{200C}' | '\u{200D}')
}

/// Whether a joiner after `c` means something: `c` is of a script whose
/// letters take their forms from their neighbours (the right-to-left ones,
/// and those of India and Sri Lanka).
pub fn uses_joiners(c: char) -> bool {
    is_rtl(c) || matches!(c, '\u{0900}'..='\u{0DFF}')
}

/// The class of a character outside the right-to-left blocks.
fn class_of(c: char) -> Class {
    match c {
        '0'..='9' | '\u{FF10}'..='\u{FF19}' => Class::En,
        '+' | '-' | '\u{2212}' => Class::Es,
        ',' | '.' | ':' | '/' | '\u{00A0}' => Class::Cs,
        '#' | '$' | '%' | '°' | '¢' | '£' | '¤' | '¥' | '€' | '\u{2030}' => Class::Et,
        _ if c.is_alphabetic() => Class::L,
        _ => Class::N,
    }
}

/// The text cut into pieces, in the order of the text.
fn pieces(text: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let mut end = start + c.len_utf8();
        let rtl_run = is_rtl(c);
        let class = if rtl_run {
            let (mut letter, mut digit) = (c.is_alphabetic(), is_rtl_digit(c));
            while let Some(&(i, d)) = chars.peek() {
                if !is_rtl(d) && !is_mark(d) && !is_joiner(d) {
                    break;
                }
                letter |= d.is_alphabetic();
                digit |= is_rtl_digit(d);
                end = i + d.len_utf8();
                chars.next();
            }
            if letter {
                Class::R
            } else if digit {
                Class::An
            } else {
                Class::N
            }
        } else {
            while let Some(&(i, d)) = chars.peek() {
                if !is_mark(d) {
                    break;
                }
                end = i + d.len_utf8();
                chars.next();
            }
            class_of(c)
        };
        out.push(Piece {
            start,
            end,
            class,
            rtl_run,
            level: 0,
        });
    }
    out
}

/// 1 (right to left) when the first strong piece is right to left, else 0.
fn paragraph_level(pieces: &[Piece]) -> u8 {
    pieces
        .iter()
        .find(|p| matches!(p.class, Class::L | Class::R))
        .map_or(0, |p| u8::from(p.class == Class::R))
}

/// Resolve the weak and neutral classes and give every piece its level.
fn resolve(pieces: &mut [Piece], base: u8) {
    let base_class = if base == 1 { Class::R } else { Class::L };
    let n = pieces.len();
    // W4: one separator between two numbers of the same kind joins them.
    for i in 1..n.saturating_sub(1) {
        let (before, after) = (pieces[i - 1].class, pieces[i + 1].class);
        match pieces[i].class {
            Class::Es | Class::Cs if before == Class::En && after == Class::En => {
                pieces[i].class = Class::En;
            }
            Class::Cs if before == Class::An && after == Class::An => {
                pieces[i].class = Class::An;
            }
            _ => {}
        }
    }
    // W5: terminators next to a number go with it.
    let mut i = 0;
    while i < n {
        if pieces[i].class != Class::Et {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && pieces[j].class == Class::Et {
            j += 1;
        }
        let touches =
            (i > 0 && pieces[i - 1].class == Class::En) || (j < n && pieces[j].class == Class::En);
        if touches {
            for p in &mut pieces[i..j] {
                p.class = Class::En;
            }
        }
        i = j;
    }
    // W6: separators and terminators left over are neutral. W7: a number
    // after left-to-right text (or at the start of a left-to-right line)
    // is left to right.
    let mut strong = base_class;
    for p in pieces.iter_mut() {
        match p.class {
            Class::Es | Class::Cs | Class::Et => p.class = Class::N,
            Class::En if strong == Class::L => p.class = Class::L,
            Class::L | Class::R => strong = p.class,
            _ => {}
        }
    }
    // N1, N2: neutrals take the direction of both sides when they agree
    // (numbers count as right to left), else the line's.
    let side = |c: Class| match c {
        Class::L => Class::L,
        _ => Class::R,
    };
    let mut i = 0;
    while i < n {
        if pieces[i].class != Class::N {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && pieces[j].class == Class::N {
            j += 1;
        }
        let before = if i == 0 {
            base_class
        } else {
            side(pieces[i - 1].class)
        };
        let after = if j == n {
            base_class
        } else {
            side(pieces[j].class)
        };
        let class = if before == after { before } else { base_class };
        for p in &mut pieces[i..j] {
            p.class = class;
        }
        i = j;
    }
    // I1, I2: the levels.
    for p in pieces.iter_mut() {
        p.level = match (base, p.class) {
            (0, Class::L) => 0,
            (0, Class::R) | (1, Class::R) => 1,
            _ => 2,
        };
    }
}

/// The pieces' indices in the order they are drawn left to right (rule
/// L2: from the highest level down to 1, turn around every stretch at that
/// level or higher).
fn visual_order(pieces: &[Piece]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..pieces.len()).collect();
    let max = pieces.iter().map(|p| p.level).max().unwrap_or(0);
    for level in (1..=max).rev() {
        let mut i = 0;
        while i < order.len() {
            if pieces[order[i]].level < level {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < order.len() && pieces[order[j]].level >= level {
                j += 1;
            }
            order[i..j].reverse();
            i = j;
        }
    }
    order
}

/// The bracket drawn for `c` in a right-to-left stretch.
fn mirrored(c: char) -> Option<char> {
    Some(match c {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        _ => return None,
    })
}

/// Add one piece to `out` as it is drawn.
fn push_piece(out: &mut String, text: &str, piece: &Piece) {
    let s = &text[piece.start..piece.end];
    if piece.rtl_run {
        // egui turns the whole run around; digits must come out in their
        // own order, so they go in turned around.
        let mut digits = Vec::new();
        for c in s.chars() {
            if is_rtl_digit(c) {
                digits.push(c);
                continue;
            }
            out.extend(digits.drain(..).rev());
            out.push(c);
        }
        out.extend(digits.drain(..).rev());
        return;
    }
    if piece.level % 2 == 1 {
        let mut chars = s.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && let Some(m) = mirrored(c)
        {
            out.push(m);
            return;
        }
    }
    out.push_str(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(s: &str) -> String {
        for_display(s).into_owned()
    }

    #[test]
    fn text_without_right_to_left_letters_is_borrowed_untouched() {
        for s in [
            "",
            "Moth Vicar",
            "Пепельный рыцарь",
            "灰の騎士",
            "हिन्दी क्षत्रिय",
            "தமிழ்",
            "(1) [x] 2.5%",
            "🔥 Ashen 🔥",
        ] {
            assert!(matches!(for_display(s), Cow::Borrowed(b) if b == s), "{s}");
        }
        // One right-to-left word needs no change either: egui draws it.
        for s in ["محمد", "سلام", "لا", "الله", "שלום", "گچ"] {
            assert!(matches!(for_display(s), Cow::Borrowed(b) if b == s), "{s}");
        }
    }

    #[test]
    fn right_to_left_words_are_drawn_last_word_first() {
        assert_eq!(shown("محارب الرماد"), "الرماد محارب");
        assert_eq!(shown("گچ پژ"), "پژ گچ");
        assert_eq!(shown("דוד שלום"), "שלום דוד");
        assert_eq!(shown("عبد الله بن علي"), "علي بن الله عبد");
        // A non-joiner stays in its word.
        assert_eq!(shown("می\u{200C}خواهم علي"), "علي می\u{200C}خواهم");
    }

    #[test]
    fn left_to_right_text_and_numbers_keep_their_own_order() {
        // A left-to-right line: the Arabic word, and the number after it
        // (which goes with the right-to-left text), read right to left.
        assert_eq!(shown("Ali علي 99"), "Ali 99 علي");
        assert_eq!(shown("Ali علي"), "Ali علي");
        // A right-to-left line: Latin words and numbers keep their order.
        assert_eq!(shown("محمد Ali Khan"), "Ali Khan محمد");
        assert_eq!(shown("محمد 2024 علي"), "علي 2024 محمد");
        assert_eq!(shown("محمد 1.5 علي"), "علي 1.5 محمد");
        assert_eq!(shown("علي 50%"), "50% علي");
        // Arabic-Indic digits go in turned around: egui turns them back.
        assert_eq!(shown("علي٢٠٢٤"), "علي٤٢٠٢");
        assert_eq!(shown("علي ١٢"), "٢١ علي");
    }

    #[test]
    fn brackets_are_mirrored_in_right_to_left_stretches() {
        assert_eq!(shown("محمد (علي)"), "(علي) محمد");
        assert_eq!(shown("[علي]"), "[علي]");
        // In a left-to-right line they stay as they are.
        assert_eq!(shown("Ali (علي)"), "Ali (علي)");
    }

    #[test]
    fn marks_stay_with_their_letter() {
        // Arabic harakat and Hebrew points are in their word's piece.
        assert_eq!(shown("مُحَمَّد عَلِي"), "عَلِي مُحَمَّد");
        assert_eq!(shown("שָׁלוֹם דָּוִד"), "דָּוִד שָׁלוֹם");
        // A Latin letter's mark stays after it in a right-to-left line.
        assert_eq!(shown("علي e\u{301}x"), "e\u{301}x علي");
    }

    /// Arbitrary text: no panic, the same characters (brackets mirrored
    /// count as one), and the same count.
    #[test]
    fn any_text_keeps_its_characters() {
        let alphabet: Vec<char> =
            "abc XY 019 .,-+%()[] محمدلاعيپژگ ١٢ שלום \u{064E}\u{0651}\u{05B8}\u{0301}灰🔥"
                .chars()
                .collect();
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let fold = |c: char| match c {
            ')' => '(',
            ']' => '[',
            _ => c,
        };
        for _ in 0..2000 {
            let len = usize::try_from(next() % 24).unwrap();
            let text: String = (0..len)
                .map(|_| alphabet[usize::try_from(next() % alphabet.len() as u64).unwrap()])
                .collect();
            let shown = for_display(&text);
            let mut a: Vec<char> = text.chars().map(fold).collect();
            let mut b: Vec<char> = shown.chars().map(fold).collect();
            a.sort_unstable();
            b.sort_unstable();
            assert_eq!(a, b, "{text:?} -> {shown:?}");
        }
    }

    /// What egui itself does with these names, with the fonts the window
    /// uses for them (Inter, then Segoe UI). Skipped on a PC without
    /// Segoe UI.
    #[test]
    fn egui_draws_the_reordered_text_right() {
        use eframe::egui::{
            Color32, FontData, FontDefinitions, FontFamily, FontId,
            epaint::text::{Fonts, TextOptions},
        };
        use std::sync::Arc;
        let dir = std::env::var_os("WINDIR")
            .map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from)
            .join("Fonts");
        let Ok(segoe) = std::fs::read(dir.join("segoeui.ttf")) else {
            return;
        };
        let mut defs = FontDefinitions::empty();
        defs.font_data.insert(
            "inter".into(),
            Arc::new(FontData::from_static(include_bytes!(
                "../../assets/fonts/Inter-Regular.otf"
            ))),
        );
        defs.font_data
            .insert("segoe".into(), Arc::new(FontData::from_owned(segoe)));
        defs.families.insert(
            FontFamily::Proportional,
            vec!["inter".to_owned(), "segoe".to_owned()],
        );
        let mut fonts = Fonts::new(TextOptions::default(), defs);
        let mut view = fonts.with_pixels_per_point(1.0);
        // The characters of the drawn glyphs, left to right (one per
        // cluster: the zero-width ones after a cluster are left out).
        let mut drawn = |s: &str| -> String {
            let galley =
                view.layout_no_wrap(s.to_owned(), FontId::proportional(20.0), Color32::WHITE);
            let mut glyphs: Vec<_> = galley.rows[0]
                .row
                .glyphs
                .iter()
                .filter(|g| g.advance_width > 0.0)
                .map(|g| (g.pos.x, g.chr))
                .collect();
            glyphs.sort_by(|a, b| a.0.total_cmp(&b.0));
            glyphs.into_iter().map(|(_, c)| c).collect()
        };
        // egui orders the runs (the words) left to right by itself.
        assert_eq!(drawn("محارب الرماد"), "براحم دامرلا");
        // Reordered: the second word on the left, each read right to left.
        for (name, seen) in [
            ("محارب الرماد", "دامرلا براحم"),
            ("محمد", "دمحم"),
            ("علي١٢٣", "١٢٣يلع"),
            ("علي ١٢", "١٢ يلع"),
            ("محمد (علي)", "(يلع) دمحم"),
            ("Ali علي 99", "Ali 99 يلع"),
            ("דוד שלום", "םולש דוד"),
            ("می\u{200C}خواهم", "مهاوخیم"),
        ] {
            assert_eq!(drawn(&for_display(name)), seen, "{name}");
        }
    }
}
