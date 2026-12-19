//! The window's look in one place: colours, fonts, sizes and spacing.
//!
//! Every part and page reads these names (*design tokens*) and never writes
//! a colour or a size of its own, so the look can be changed here alone.
//! The palette is "Charcoal"; the fonts are Inter for text, Barlow
//! Condensed for numbers and Cinzel for the app's name.
//!
//! # Fonts
//!
//! The font files are compiled into the exe (`assets/fonts/`, all under the
//! SIL Open Font License; see the README there). egui's own default fonts
//! are not used. Each role is a *font family* a text asks for by name
//! ([`text`], [`strong`], [`number`], [`title`]).

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Colours
// ---------------------------------------------------------------------------

/// The window behind everything.
pub const BG: Color32 = Color32::from_rgb(0x17, 0x15, 0x12);
/// The top bar and the footer.
pub const BAR: Color32 = Color32::from_rgb(0x12, 0x10, 0x0E);
/// Raised surfaces: cards, the side panel, menus.
pub const PANEL: Color32 = Color32::from_rgb(0x21, 0x1E, 0x1A);
/// A surface under the pointer, one step lighter than [`PANEL`].
pub const PANEL_HOVER: Color32 = Color32::from_rgb(0x2A, 0x26, 0x21);
/// Hairlines and outlines.
pub const LINE: Color32 = Color32::from_rgb(0x32, 0x2D, 0x27);
/// Main text.
pub const TEXT: Color32 = Color32::from_rgb(0xEA, 0xE4, 0xD6);
/// Secondary text and idle icons.
pub const MUTED: Color32 = Color32::from_rgb(0x9A, 0x91, 0x82);
/// The accent: the app's name, a switch that is on, keyboard focus, a
/// relayed path.
pub const EMBER: Color32 = Color32::from_rgb(0xE0, 0x7B, 0x39);
/// A direct path.
pub const BLUE: Color32 = Color32::from_rgb(0x6F, 0xA8, 0xC9);
/// Worth a look.
pub const WARN: Color32 = Color32::from_rgb(0xF4, 0xA2, 0x61);
/// Needs action.
pub const BAD: Color32 = Color32::from_rgb(0xE8, 0x80, 0x6C);

/// The filled part of a health bar.
pub const HEALTH: Color32 = Color32::from_rgb(0xB5, 0x47, 0x3C);
// The sides of a session (a row's left edge and side icon; never text, and
// never the only sign: the icon's shape and its label say it too). The
// host's is EMBER.
pub const SIDE_WHITE: Color32 = Color32::from_rgb(0xD9, 0xDC, 0xDF);
pub const SIDE_GOLD: Color32 = Color32::from_rgb(0xE3, 0xB3, 0x41);
pub const SIDE_RED: Color32 = Color32::from_rgb(0xD9, 0x53, 0x4A);
pub const SIDE_PURPLE: Color32 = Color32::from_rgb(0xA7, 0x7B, 0xD1);
/// A covenant's area defender: blue leaning to violet, between SIDE_BLUE
/// and SIDE_PURPLE and darker than both.
pub const SIDE_INDIGO: Color32 = Color32::from_rgb(0x6B, 0x62, 0xD9);
/// Deeper than BLUE (the "direct" path tag), so the two aren't confused.
pub const SIDE_BLUE: Color32 = Color32::from_rgb(0x5B, 0x8F, 0xD6);

/// `color` at `alpha` (0 to 1) of its strength, for tinted backgrounds.
pub fn tint(color: Color32, alpha: f32) -> Color32 {
    color.gamma_multiply(alpha)
}

// ---------------------------------------------------------------------------
// Sizes and spacing
// ---------------------------------------------------------------------------

/// Text sizes, in points.
pub const SIZE_SMALL: f32 = 12.0;
pub const SIZE_BODY: f32 = 14.0;
pub const SIZE_HEADING: f32 = 18.0;
/// The big number of a session row (ping).
pub const SIZE_NUMBER: f32 = 24.0;

/// The spacing scale: every gap and padding is one of these.
pub const GAP_XS: f32 = 4.0;
pub const GAP_S: f32 = 8.0;
pub const GAP_M: f32 = 12.0;
pub const GAP_L: f32 = 16.0;
pub const GAP_XL: f32 = 24.0;

/// Corner radius of controls (buttons, chips, fields).
pub const RADIUS: u8 = 6;
/// Corner radius of surfaces (cards, panels, menus).
pub const RADIUS_PANEL: u8 = 10;
/// Height of a button, a field and a dropdown.
pub const CONTROL_HEIGHT: f32 = 28.0;
/// Width of an outline icon's stroke at the 24-point drawing size.
pub const ICON_STROKE: f32 = 1.6;
/// The shadow under floating surfaces (menus, toasts, tooltips).
pub const SHADOW: egui::Shadow = egui::Shadow {
    offset: [0, 8],
    blur: 22,
    spread: 0,
    color: Color32::from_black_alpha(115),
};
/// The outline around the part that has keyboard focus.
pub const FOCUS: Stroke = Stroke {
    width: 2.0,
    color: EMBER,
};

// ---------------------------------------------------------------------------
// Motion
// ---------------------------------------------------------------------------

// The design brief (round 7): subtle and functional, 150 to 250 ms, no
// bounce; a changed figure never animates; nothing moves while idle; the
// "Animations" setting and Windows' own switch it all off.

/// A fade: a toast or a row coming and going. Seconds.
pub const MOTION_FAST_S: f32 = 0.15;
/// A part opening or folding, a surface travelling (a row's expanded part,
/// a switch, the Details panel sliding from its edge). This is what egui's
/// own animations take while motion is on.
pub const MOTION_S: f32 = 0.20;

/// Whether things may move now: the setting and Windows' own are both on
/// (`App::apply_animations` sets egui's animation time to 0 otherwise).
pub fn moves(ctx: &egui::Context) -> bool {
    ctx.global_style().animation_time > 0.0
}

/// Ease out (fast first, settling without overshoot): `t` from 0 to 1.
pub fn ease(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

const INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.otf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.otf");
const BARLOW_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/BarlowCondensed-Medium.ttf");
const BARLOW_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/BarlowCondensed-SemiBold.ttf");
const CINZEL_BOLD: &[u8] = include_bytes!("../../assets/fonts/Cinzel-Bold.ttf");

/// Family names for the roles beyond plain text.
const STRONG: &str = "strong";
const NUMBER: &str = "number";
const NUMBER_STRONG: &str = "number-strong";
const TITLE: &str = "title";

/// Plain text (Inter Regular).
pub fn text(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// Emphasised text: names, headings, button labels (Inter SemiBold).
pub fn strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(STRONG.into()))
}

/// Numbers (Barlow Condensed Medium). Draw them with `parts::number`, which
/// gives every digit the same width.
pub fn number(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(NUMBER.into()))
}

/// Numbers that need attention (Barlow Condensed SemiBold).
pub fn number_strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(NUMBER_STRONG.into()))
}

/// The app's name (Cinzel Bold).
pub fn title(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(TITLE.into()))
}

/// The font files and which family uses which. Inter Regular is every
/// family's fallback, so a character a face lacks still shows.
fn fonts() -> FontDefinitions {
    let mut defs = FontDefinitions::empty();
    for (name, bytes) in [
        ("inter", INTER_REGULAR),
        ("inter-semibold", INTER_SEMIBOLD),
        ("barlow-medium", BARLOW_MEDIUM),
        ("barlow-semibold", BARLOW_SEMIBOLD),
        ("cinzel-bold", CINZEL_BOLD),
    ] {
        defs.font_data
            .insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }
    let with_fallback = |first: &str| vec![first.to_owned(), "inter".to_owned()];
    defs.families
        .insert(FontFamily::Proportional, vec!["inter".to_owned()]);
    // There is no fixed-width face: nothing in the window needs one.
    defs.families
        .insert(FontFamily::Monospace, vec!["inter".to_owned()]);
    for (family, first) in [
        (STRONG, "inter-semibold"),
        (NUMBER, "barlow-medium"),
        (NUMBER_STRONG, "barlow-semibold"),
        (TITLE, "cinzel-bold"),
    ] {
        defs.families
            .insert(FontFamily::Name(family.into()), with_fallback(first));
    }
    defs
}

/// Windows' own fonts for the writing the embedded faces lack, in the order
/// they are asked: players' names come in every script. File names in
/// Windows' font folder, with the face's number in a collection file. A
/// file this PC lacks is skipped.
///
/// Segoe UI: Arabic (with the Persian and Urdu letters and the
/// presentation forms), Hebrew, Armenian, Georgian and more Latin, Greek
/// and Cyrillic than Inter has. Microsoft YaHei: Chinese and Japanese
/// (shared characters in their Chinese shapes). Malgun Gothic: Korean.
/// Microsoft JhengHei and Yu Gothic: characters YaHei lacks. Leelawadee
/// UI: Thai, Lao, Khmer. Nirmala UI: the scripts of India and Sinhala.
/// Ebrima: African scripts. Myanmar Text. Segoe UI Symbol: symbols and
/// one-colour emoji.
///
/// egui shapes each run of one font: Arabic letters join, Indic letters
/// form their conjuncts, a right-to-left word is drawn right to left. It
/// does not order the runs: the words of a right-to-left name would follow
/// each other left to right, which `script::for_display` puts right.
const SYSTEM_FONTS: [(&str, u32); 11] = [
    ("segoeui.ttf", 0),
    ("msyh.ttc", 0),
    ("malgun.ttf", 0),
    ("msjh.ttc", 0),
    ("YuGothR.ttc", 0),
    ("LeelawUI.ttf", 0),
    ("Nirmala.ttc", 0),
    ("Nirmala.ttf", 0),
    ("ebrima.ttf", 0),
    ("mmrtext.ttf", 0),
    ("seguisym.ttf", 0),
];

/// No font file larger than this is taken.
const SYSTEM_FONT_MAX: u64 = 96 * 1024 * 1024;

/// Add the fonts of [`SYSTEM_FONTS`] that this PC has, behind the embedded
/// ones in every family. The files are mapped, not read: they are tens of
/// megabytes together, and a mapped file costs memory only for the parts
/// a drawn character touches (and shares it with every other program
/// showing the same font).
fn system_fonts(defs: &mut FontDefinitions) {
    let dir = std::env::var_os("WINDIR")
        .map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from)
        .join("Fonts");
    let mut added = Vec::new();
    for (file, index) in SYSTEM_FONTS {
        let Some(bytes) = map_file(&dir.join(file)) else {
            continue;
        };
        let name = format!("system-{}", added.len());
        let mut data = FontData::from_static(bytes);
        data.index = index;
        defs.font_data.insert(name.clone(), Arc::new(data));
        added.push(name);
    }
    for names in defs.families.values_mut() {
        names.extend(added.iter().cloned());
    }
}

/// The whole of a file as memory that stays for the life of the program
/// (the mapping is never taken away again). `None`: no such file, an empty
/// or too large one, or Windows refused.
pub(super) fn map_file(path: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
    };
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 || len > SYSTEM_FONT_MAX {
        return None;
    }
    // SAFETY: the file is open for reading and mapped read-only in whole;
    // the view is never unmapped, so the slice of the file's length at
    // its address stays valid for the life of the program. Windows keeps
    // a mapped font file's content in place (a font being replaced gets a
    // new file). The mapping handle is closed: the view keeps it alive.
    unsafe {
        let mapping = CreateFileMappingW(
            HANDLE(file.as_raw_handle()),
            None,
            PAGE_READONLY,
            0,
            0,
            None,
        )
        .ok()?;
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
        let _ = CloseHandle(mapping);
        if view.Value.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(
            view.Value.cast::<u8>(),
            usize::try_from(len).ok()?,
        ))
    }
}

// ---------------------------------------------------------------------------
// Applying the theme
// ---------------------------------------------------------------------------

/// Give `ctx` the fonts and the look. Called once when the window opens.
pub fn install(ctx: &egui::Context) {
    let mut defs = fonts();
    system_fonts(&mut defs);
    ctx.set_fonts(defs);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        style.text_styles = [
            (TextStyle::Small, text(SIZE_SMALL)),
            (TextStyle::Body, text(SIZE_BODY)),
            (TextStyle::Button, strong(SIZE_BODY)),
            (TextStyle::Heading, strong(SIZE_HEADING)),
            (TextStyle::Monospace, text(SIZE_BODY)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(GAP_S, GAP_S);
        style.spacing.button_padding = egui::vec2(GAP_M, GAP_XS);
        style.spacing.interact_size.y = CONTROL_HEIGHT;

        // egui's own widgets (used where no part of ours exists yet) take
        // the same colours as the parts in `parts.rs`.
        let v = &mut style.visuals;
        v.override_text_color = Some(TEXT);
        v.panel_fill = BG;
        v.window_stroke = Stroke::new(1.0, LINE);
        v.extreme_bg_color = BAR;
        v.faint_bg_color = PANEL;
        v.hyperlink_color = BLUE;
        // Tooltips and egui's own popups: the floating surface of
        // `parts.rs`.
        v.window_fill = PANEL_HOVER;
        v.popup_shadow = SHADOW;
        v.window_shadow = SHADOW;
        v.menu_corner_radius = egui::CornerRadius::same(RADIUS);
        v.window_corner_radius = egui::CornerRadius::same(RADIUS_PANEL);
        v.selection.bg_fill = tint(EMBER, 0.35);
        v.selection.stroke = Stroke::new(1.0, EMBER);
        let radius = egui::CornerRadius::same(RADIUS);
        for (w, fill) in [
            (&mut v.widgets.noninteractive, PANEL),
            (&mut v.widgets.inactive, PANEL),
            (&mut v.widgets.hovered, PANEL_HOVER),
            (&mut v.widgets.active, PANEL_HOVER),
            (&mut v.widgets.open, PANEL_HOVER),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = Stroke::new(1.0, LINE);
            w.fg_stroke = Stroke::new(1.0, TEXT);
            w.corner_radius = radius;
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, MUTED);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance of a colour.
    fn luminance(c: Color32) -> f32 {
        let ch = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (hi, lo) = (
            luminance(a).max(luminance(b)),
            luminance(a).min(luminance(b)),
        );
        (hi + 0.05) / (lo + 0.05)
    }

    /// Every text colour stays readable (WCAG AA, 4.5:1) on every surface
    /// text is drawn on.
    #[test]
    fn text_colours_are_readable_on_every_surface() {
        for surface in [BG, BAR, PANEL, PANEL_HOVER] {
            for colour in [TEXT, MUTED, EMBER, BLUE, WARN, BAD] {
                let c = contrast(colour, surface);
                assert!(c >= 4.5, "{colour:?} on {surface:?}: {c:.2}");
            }
        }
    }

    /// Every family names font data that exists, and falls back to Inter.
    #[test]
    fn every_family_has_its_fonts() {
        let defs = fonts();
        assert_eq!(defs.families.len(), 6);
        for (family, names) in &defs.families {
            assert!(!names.is_empty(), "{family:?}");
            assert_eq!(names.last().map(String::as_str), Some("inter"));
            for n in names {
                assert!(defs.font_data.contains_key(n), "{family:?}: {n}");
            }
        }
    }
}
