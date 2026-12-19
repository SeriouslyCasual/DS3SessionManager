//! Hotkeys (Settings, Hotkeys): keys that reach ds3sm while the game or
//! ds3sm itself is in front, or everywhere. All off until switched on.
//!
//! # What a key does
//!
//! Each [`Function`] does what the matching click does; the window carries
//! it out (`App::hotkey`, `mod.rs`). The two that change the game, leaving
//! the session and refreshing the game's block list, exist only in builds
//! with the `actions` feature, and their words live in `actions.rs`.
//!
//! A hotkey is a set of one to four keys held together ([`Chord`]): "C+1",
//! "Ctrl+Alt+L", a bare "F8", "Mouse 4", "C+Mouse 5". Left and right Ctrl,
//! Alt, Shift and Win count as one key each.
//!
//! # How keys are read
//!
//! Only Windows' Raw Input: no hook, no polling of key states, nothing read
//! from or sent to the game, no input made up. One thread of its own
//! (`gui-hotkeys`, [`Hotkeys`]) owns a message-only window and asks Windows
//! for the keyboard's input (`RIDEV_INPUTSINK`: also while another program
//! is in front) only while the switch is on and a function has a key, or
//! while a key is being set; and for the mouse's only while a bound hotkey
//! holds a mouse button, or while a key is being set. Otherwise nothing is
//! registered and the thread sleeps in `GetMessageW`; there is no timer.
//! Windows delivers the input to that thread, never to the window's, so the
//! window and the game are not slowed by it. A mouse sends a message for
//! each move: the thread reads it into a buffer on its stack and drops it at
//! once unless a button changed.
//!
//! The thread keeps the set of keys held down, but only of keys that are
//! part of some bound hotkey ([`Matcher`]); every other key is dropped as it
//! arrives and is never stored, logged or passed on. A hotkey fires on the
//! press that completes it, once per press; when one press completes
//! several, the one with the most keys fires. Before it fires, each of its
//! other keys is confirmed once with `GetAsyncKeyState` (a key let go while
//! the thread could not see it, as on the lock screen, is dropped from the
//! set). In the "in front" mode, the window in front is looked at only then.
//! Nothing fires while a text field of ds3sm has the keyboard.
//!
//! Every registration is undone when it is no longer needed, when the
//! thread ends and, on a panic, when its holder is dropped ([`Devices`]).
//!
//! # Setting a key
//!
//! A key button on the Settings page starts a capture, done by the thread
//! ([`capture_step`]): it collects the keys going down and, when the first
//! of them is let go, reports the set held then. Escape alone cancels,
//! Backspace alone clears. A left or right mouse button counts only
//! together with another key. During the capture nothing fires, and the
//! window keeps the keyboard's events (and the mouse buttons taken by the
//! capture) from its pages ([`CaptureState::filter`]).

use crate::config::HotkeySettings;
use eframe::egui;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, HWND_MESSAGE, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_INPUT,
};
use windows::core::{PCWSTR, w};

/// How many Session rows the Expand and Details keys reach.
pub const SLOTS: u8 = 5;
/// The most keys a hotkey can have.
const MAX_KEYS: usize = 4;

// ---------------------------------------------------------------------------
// The functions
// ---------------------------------------------------------------------------

/// What a hotkey can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Function {
    /// Leave the session at once (`actions` feature).
    #[cfg(feature = "actions")]
    Leave,
    /// Expand or fold the Nth Session row (1 to [`SLOTS`]).
    Expand(u8),
    /// Open or close the Details panel for the Nth Session row.
    Details(u8),
    /// Make the game re-read its block list (`actions` feature).
    #[cfg(feature = "actions")]
    RefreshBlocks,
    /// The Connection page's thorough check.
    ThoroughCheck,
    /// Show ds3sm, or minimise it when it can be seen.
    ShowHide,
    /// Hide the in-game overlay, or show it again.
    Overlay,
    /// Close the Details panel and fold every row.
    ClosePanel,
}

impl Function {
    /// Every function, in the Settings page's order.
    pub const ALL: &[Function] = &[
        #[cfg(feature = "actions")]
        Function::Leave,
        Function::Expand(1),
        Function::Expand(2),
        Function::Expand(3),
        Function::Expand(4),
        Function::Expand(5),
        Function::Details(1),
        Function::Details(2),
        Function::Details(3),
        Function::Details(4),
        Function::Details(5),
        #[cfg(feature = "actions")]
        Function::RefreshBlocks,
        Function::ThoroughCheck,
        Function::ShowHide,
        Function::Overlay,
        Function::ClosePanel,
    ];

    /// Its name in `[window.hotkeys.keys]`.
    pub fn name(self) -> String {
        match self {
            #[cfg(feature = "actions")]
            Function::Leave => super::actions::HOTKEY_LEAVE.0.into(),
            Function::Expand(n) => format!("expand_{n}"),
            Function::Details(n) => format!("details_{n}"),
            #[cfg(feature = "actions")]
            Function::RefreshBlocks => super::actions::HOTKEY_REFRESH.0.into(),
            Function::ThoroughCheck => "thorough_check".into(),
            Function::ShowHide => "show_hide".into(),
            Function::Overlay => "overlay".into(),
            Function::ClosePanel => "close_panel".into(),
        }
    }

    /// The function a name of `[window.hotkeys.keys]` stands for.
    #[cfg(test)]
    fn from_name(name: &str) -> Option<Function> {
        Self::ALL.iter().copied().find(|f| f.name() == name)
    }

    /// Its name for people.
    pub fn label(self) -> String {
        match self {
            #[cfg(feature = "actions")]
            Function::Leave => super::actions::HOTKEY_LEAVE.1.into(),
            Function::Expand(n) => format!("Expand player {n}"),
            Function::Details(n) => format!("Details of player {n}"),
            #[cfg(feature = "actions")]
            Function::RefreshBlocks => super::actions::HOTKEY_REFRESH.1.into(),
            Function::ThoroughCheck => "Thorough check".into(),
            Function::ShowHide => "Show or hide ds3sm".into(),
            Function::Overlay => "Show or hide the overlay".into(),
            Function::ClosePanel => "Close the panel".into(),
        }
    }

    /// The plain line under its Settings row (the five Expand and the five
    /// Details keys share one).
    pub fn line(self) -> &'static str {
        match self {
            #[cfg(feature = "actions")]
            Function::Leave => super::actions::HOTKEY_LEAVE.2,
            Function::Expand(_) => {
                "Unfold or fold that row of the Session page, counted from the top."
            }
            Function::Details(_) => {
                "Open or close the Details panel for that row of the Session page."
            }
            #[cfg(feature = "actions")]
            Function::RefreshBlocks => super::actions::HOTKEY_REFRESH.2,
            Function::ThoroughCheck => "Run the Connection page's thorough check.",
            Function::ShowHide => "Show ds3sm, or minimise it when it can be seen.",
            Function::Overlay => {
                "Hide the in-game overlay until the key is pressed again. Needs the overlay \
                 switched on."
            }
            Function::ClosePanel => "Close the Details panel and fold every row.",
        }
    }
}

/// The suggested keys, offered when the switch is first turned on and under
/// "Advanced". One table, easy to change.
const SUGGESTED: &[(Function, &str)] = &[
    #[cfg(feature = "actions")]
    (Function::Leave, "Ctrl+Alt+D"),
    (Function::Details(1), "D+1"),
    (Function::Details(2), "D+2"),
    (Function::Details(3), "D+3"),
    (Function::Details(4), "D+4"),
    (Function::Details(5), "D+5"),
    (Function::Expand(1), "E+1"),
    (Function::Expand(2), "E+2"),
    (Function::Expand(3), "E+3"),
    (Function::Expand(4), "E+4"),
    (Function::Expand(5), "E+5"),
    #[cfg(feature = "actions")]
    (Function::RefreshBlocks, "Ctrl+Shift+R"),
    (Function::ThoroughCheck, "Ctrl+Alt+T"),
    (Function::ShowHide, "Ctrl+Shift+H"),
    (Function::ClosePanel, "Ctrl+Alt+Shift+X"),
];

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Windows' virtual-key codes used by name below.
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_ALT: u16 = 0x12;
const VK_WIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_LBUTTON: u16 = 0x01;
const VK_RBUTTON: u16 = 0x02;
const VK_ESCAPE: u16 = 0x1B;
const VK_BACK: u16 = 0x08;
const VK_A: u16 = 0x41;
const VK_0: u16 = 0x30;
const VK_F1: u16 = 0x70;
const VK_NUMPAD0: u16 = 0x60;

/// The modifiers, in the order a hotkey's text shows them.
const MODIFIERS: [(u16, &str); 4] = [
    (VK_CONTROL, "Ctrl"),
    (VK_ALT, "Alt"),
    (VK_SHIFT, "Shift"),
    (VK_WIN, "Win"),
];

/// The mouse buttons, by the virtual-key codes Windows gives them.
const MOUSE: [(u16, &str); 5] = [
    (VK_LBUTTON, "Mouse left"),
    (VK_RBUTTON, "Mouse right"),
    (0x04, "Mouse middle"),
    (0x05, "Mouse 4"),
    (0x06, "Mouse 5"),
];

/// The keys besides the modifiers, letters, digits, F1 to F12 and the
/// numpad digits.
const OTHER_KEYS: [(u16, &str); 26] = [
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x24, "Home"),
    (0x23, "End"),
    (0x21, "Page Up"),
    (0x22, "Page Down"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x20, "Space"),
    (0x09, "Tab"),
    (0x0D, "Enter"),
    (VK_BACK, "Backspace"),
    (VK_ESCAPE, "Esc"),
    (0xC0, "`"),
    (0xBD, "-"),
    (0xBB, "="),
    (0xDB, "["),
    (0xDD, "]"),
    (0xDC, "\\"),
    (0xBA, ";"),
    (0xDE, "'"),
    (0xBC, ","),
    (0xBE, "."),
    (0xBF, "/"),
];

/// Every virtual-key code a hotkey can use.
fn all_keys() -> impl Iterator<Item = u16> {
    MODIFIERS
        .iter()
        .map(|k| k.0)
        .chain(VK_A..VK_A + 26)
        .chain(VK_0..VK_0 + 10)
        .chain(VK_F1..VK_F1 + 12)
        .chain(VK_NUMPAD0..VK_NUMPAD0 + 10)
        .chain(OTHER_KEYS.iter().map(|k| k.0))
        .chain(MOUSE.iter().map(|k| k.0))
}

/// A key's name (`None`: not a key a hotkey can use).
fn key_name(vk: u16) -> Option<String> {
    let named = |table: &[(u16, &str)]| table.iter().find(|k| k.0 == vk).map(|k| k.1.to_owned());
    match vk {
        _ if (VK_A..VK_A + 26).contains(&vk) => char::from_u32(u32::from(vk)).map(String::from),
        _ if (VK_0..VK_0 + 10).contains(&vk) => Some((vk - VK_0).to_string()),
        _ if (VK_F1..VK_F1 + 12).contains(&vk) => Some(format!("F{}", vk - VK_F1 + 1)),
        _ if (VK_NUMPAD0..VK_NUMPAD0 + 10).contains(&vk) => {
            Some(format!("Numpad {}", vk - VK_NUMPAD0))
        }
        _ => named(&MODIFIERS)
            .or_else(|| named(&OTHER_KEYS))
            .or_else(|| named(&MOUSE)),
    }
}

/// Whether a hotkey can use the key `vk`.
fn known(vk: u16) -> bool {
    key_name(vk).is_some()
}

/// Whether `vk` is a mouse button.
fn is_mouse(vk: u16) -> bool {
    MOUSE.iter().any(|k| k.0 == vk)
}

/// Whether `vk` is the left or the right mouse button, which count only
/// together with another key.
fn is_click(vk: u16) -> bool {
    vk == VK_LBUTTON || vk == VK_RBUTTON
}

/// `text` without spaces, in small letters: names compare so.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The virtual-key code of a key's name, in any case and spacing.
fn key_named(name: &str) -> Option<u16> {
    let want = squash(name);
    match want.as_str() {
        "control" => return Some(VK_CONTROL),
        "windows" => return Some(VK_WIN),
        _ => {}
    }
    all_keys().find(|vk| key_name(*vk).is_some_and(|n| squash(&n) == want))
}

/// Where a key stands in a hotkey's text: the modifiers first (Ctrl, Alt,
/// Shift, Win), then letters, digits, F keys, numpad digits, the other keys
/// of the keyboard and last the mouse buttons, each group by code ("C+1",
/// "Ctrl+Shift+Mouse 5").
fn rank(vk: u16) -> u16 {
    let group = if let Some(at) = MODIFIERS.iter().position(|m| m.0 == vk) {
        return at as u16;
    } else if (VK_A..VK_A + 26).contains(&vk) {
        1
    } else if (VK_0..VK_0 + 10).contains(&vk) {
        2
    } else if (VK_F1..VK_F1 + 12).contains(&vk) {
        3
    } else if (VK_NUMPAD0..VK_NUMPAD0 + 10).contains(&vk) {
        4
    } else if is_mouse(vk) {
        6
    } else {
        5
    };
    (group << 8) + vk
}

/// A hotkey: a set of one to [`MAX_KEYS`] keys held together, each a
/// Windows virtual-key code (the mouse buttons by theirs). Kept in the
/// order of [`rank`], so two chords are equal when their sets are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    keys: [u16; MAX_KEYS],
    len: u8,
}

impl Chord {
    /// No key (a capture starts so; never a hotkey).
    const EMPTY: Chord = Chord {
        keys: [0; MAX_KEYS],
        len: 0,
    };

    /// Its keys, in display order.
    fn keys(&self) -> &[u16] {
        &self.keys[..usize::from(self.len)]
    }

    fn contains(&self, vk: u16) -> bool {
        self.keys().contains(&vk)
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Add `vk` in its place; `false` if it is there already or the chord
    /// is full.
    fn insert(&mut self, vk: u16) -> bool {
        let len = usize::from(self.len);
        if self.contains(vk) || len == MAX_KEYS {
            return false;
        }
        let at = self.keys[..len]
            .iter()
            .position(|k| rank(*k) > rank(vk))
            .unwrap_or(len);
        self.keys.copy_within(at..len, at + 1);
        self.keys[at] = vk;
        self.len += 1;
        true
    }

    /// Whether one of its keys is a mouse button.
    fn has_mouse(&self) -> bool {
        self.keys().iter().any(|k| is_mouse(*k))
    }

    /// Whether it is only left or right mouse buttons: it would fire on
    /// every click, so it is no hotkey.
    fn only_clicks(&self) -> bool {
        self.keys().iter().all(|k| is_click(*k))
    }

    /// Read a hotkey as written in the settings file ("Ctrl+Alt+L", "C+1",
    /// "C+Mouse 5"): key names joined by "+", in any order, case and
    /// spacing.
    pub fn parse(text: &str) -> Result<Chord, String> {
        if text.trim().is_empty() {
            return Err("no key".into());
        }
        let mut chord = Chord::EMPTY;
        for part in text.split('+') {
            if squash(part).is_empty() {
                return Err("an empty part".into());
            }
            let vk =
                key_named(part).ok_or_else(|| format!("a key it doesn't know: {}", part.trim()))?;
            if chord.contains(vk) {
                return Err(format!("{} twice", part.trim()));
            }
            if !chord.insert(vk) {
                return Err(format!("more than {MAX_KEYS} keys"));
            }
        }
        if chord.only_clicks() {
            return Err("only the left or right mouse button".into());
        }
        Ok(chord)
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, vk) in self.keys().iter().enumerate() {
            if at > 0 {
                f.write_str("+")?;
            }
            match key_name(*vk) {
                Some(name) => f.write_str(&name)?,
                None => write!(f, "0x{vk:02X}")?,
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The settings
// ---------------------------------------------------------------------------

/// The key of `f` in the settings, if it has one that can be read.
pub fn key_of(h: &HotkeySettings, f: Function) -> Option<Chord> {
    h.keys
        .get(&f.name())
        .and_then(|text| Chord::parse(text).ok())
}

/// The keys in force: each function with a key that can be read, in the
/// page's order. A name the build doesn't know is ignored, and so is a key
/// a function before it already has.
pub fn bindings(keys: &BTreeMap<String, String>) -> Vec<(Function, Chord)> {
    let mut out: Vec<(Function, Chord)> = Vec::new();
    for f in Function::ALL {
        let Some(chord) = keys.get(&f.name()).and_then(|t| Chord::parse(t).ok()) else {
            continue;
        };
        if !out.iter().any(|(_, c)| *c == chord) {
            out.push((*f, chord));
        }
    }
    out
}

/// [`bindings`], worked out again only when the keys' texts change: the
/// window asks for them every frame.
#[derive(Default)]
pub struct Bindings {
    /// The texts `keys` was worked out from.
    from: Option<BTreeMap<String, String>>,
    keys: Vec<(Function, Chord)>,
}

impl Bindings {
    /// The keys in force for these texts.
    pub fn of(&mut self, keys: &BTreeMap<String, String>) -> &[(Function, Chord)] {
        if self.from.as_ref() != Some(keys) {
            self.keys = bindings(keys);
            self.from = Some(keys.clone());
        }
        &self.keys
    }
}

/// Give `f` the key `chord` (`None`: no key). Another function that had the
/// same key loses it; those are returned.
pub fn set_key(h: &mut HotkeySettings, f: Function, chord: Option<Chord>) -> Vec<Function> {
    let mut lost = Vec::new();
    match chord {
        Some(chord) => {
            for other in Function::ALL.iter().copied().filter(|o| *o != f) {
                if key_of(h, other) == Some(chord) {
                    h.keys.remove(&other.name());
                    lost.push(other);
                }
            }
            h.keys.insert(f.name(), chord.to_string());
        }
        None => {
            h.keys.remove(&f.name());
        }
    }
    lost
}

/// Give every function its suggested key.
pub fn use_suggested(h: &mut HotkeySettings) {
    clear_all(h);
    for (f, text) in SUGGESTED {
        h.keys.insert(f.name(), (*text).to_owned());
    }
}

/// Take every function's key away. Names this build doesn't know are left
/// in the file as they are.
pub fn clear_all(h: &mut HotkeySettings) {
    for f in Function::ALL {
        h.keys.remove(&f.name());
    }
}

// ---------------------------------------------------------------------------
// Matching and setting keys (pure, tested)
// ---------------------------------------------------------------------------

/// The keys held down, of those in some bound hotkey, and which hotkey a
/// press completes.
struct Matcher {
    bound: Vec<(Function, Chord)>,
    /// The keys down now; room for every bound key, so it never grows.
    down: Vec<u16>,
}

impl Matcher {
    fn new(bound: Vec<(Function, Chord)>) -> Matcher {
        let room = bound.iter().map(|(_, c)| c.keys().len()).sum();
        Matcher {
            bound,
            down: Vec::with_capacity(room),
        }
    }

    /// Whether `vk` is part of some bound hotkey.
    fn wanted(&self, vk: u16) -> bool {
        self.bound.iter().any(|(_, c)| c.contains(vk))
    }

    /// Take a key going down (`pressed`) or up; returns the function whose
    /// hotkey the press completes. `still_down` confirms, once each, that
    /// a key in the set is really down; one that is not leaves the set.
    fn key(
        &mut self,
        vk: u16,
        pressed: bool,
        still_down: &mut impl FnMut(u16) -> bool,
    ) -> Option<Function> {
        if !pressed {
            self.down.retain(|k| *k != vk);
            return None;
        }
        // A key no hotkey uses is not kept; a key already down repeats.
        if !self.wanted(vk) || self.down.contains(&vk) {
            return None;
        }
        self.down.push(vk);
        // The keys confirmed down at this press, one bit per code.
        let mut confirmed = [0u64; 4];
        let bit = |k: u16| (usize::from(k >> 6) & 3, 1u64 << (k & 63));
        loop {
            // The completed hotkey with the most keys; on a tie, the first
            // on the page.
            let mut best: Option<(Function, Chord)> = None;
            for (f, c) in &self.bound {
                let complete = c.contains(vk) && c.keys().iter().all(|k| self.down.contains(k));
                if complete && best.is_none_or(|(_, b)| c.len > b.len) {
                    best = Some((*f, *c));
                }
            }
            let (f, chord) = best?;
            let mut gone = None;
            for k in chord.keys().iter().copied().filter(|k| *k != vk) {
                let (word, mask) = bit(k);
                if confirmed[word] & mask != 0 {
                    continue;
                }
                if !still_down(k) {
                    gone = Some(k);
                    break;
                }
                confirmed[word] |= mask;
            }
            match gone {
                None => return Some(f),
                Some(k) => self.down.retain(|d| *d != k),
            }
        }
    }
}

/// What a capture ends with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Captured {
    Cancel,
    /// No key for the function.
    Clear,
    Key(Chord),
}

/// Take a key going down or up during a capture: the keys going down are
/// collected in `held` (at most [`MAX_KEYS`]) and the first of them let go
/// ends the capture with the set (`None`: it goes on). Escape alone
/// cancels, Backspace alone clears; a left or right mouse button counts
/// only when another key is held already.
fn capture_step(held: &mut Chord, vk: u16, pressed: bool) -> Option<Captured> {
    if pressed {
        if known(vk) && !(is_click(vk) && held.is_empty()) {
            let _ = held.insert(vk);
        }
        return None;
    }
    if !held.contains(vk) {
        return None;
    }
    let got = match held.keys() {
        [VK_ESCAPE] => Captured::Cancel,
        [VK_BACK] => Captured::Clear,
        _ => Captured::Key(*held),
    };
    *held = Chord::EMPTY;
    Some(got)
}

/// Call `each` with every key change in one Raw Input message: the key's
/// virtual-key code and whether it went down. Left and right Ctrl, Alt,
/// Shift and Win give one code each; the shift presses Windows makes up
/// for the number pad, and keys with no code, give none.
fn changes(raw: &RAWINPUT, mut each: impl FnMut(u16, bool)) {
    if raw.header.dwType == RIM_TYPEMOUSE.0 {
        // SAFETY: the header says the union holds a mouse's data.
        let flags = u32::from(unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags });
        // A move with no button change: nothing to do.
        if flags & 0x3FF == 0 {
            return;
        }
        for (at, (vk, _)) in MOUSE.iter().enumerate() {
            let down_bit = 1 << (2 * at);
            if flags & down_bit != 0 {
                each(*vk, true);
            }
            if flags & (down_bit << 1) != 0 {
                each(*vk, false);
            }
        }
    } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        // SAFETY: the header says the union holds a keyboard's data.
        let k = unsafe { raw.data.keyboard };
        let flags = u32::from(k.Flags);
        let vk = match k.VKey {
            0xA0 | 0xA1 => VK_SHIFT,
            0xA2 | 0xA3 => VK_CONTROL,
            0xA4 | 0xA5 => VK_ALT,
            VK_RWIN => VK_WIN,
            other => other,
        };
        let made_up = vk == 0
            || vk == 0xFF
            || (vk == VK_SHIFT && flags & RI_KEY_E0 != 0)
            || (vk == VK_CONTROL && flags & RI_KEY_E1 != 0);
        if !made_up {
            each(vk, flags & RI_KEY_BREAK == 0);
        }
    }
}

/// While a key button waits for keys, the window's side of the capture:
/// which capture it is, and the events its pages must not see.
#[derive(Default)]
pub struct CaptureState {
    /// The function being set, and the capture's number (each new capture
    /// gets one, so a late answer to an earlier one is ignored).
    function: Option<Function>,
    id: u32,
    /// A left or right button press kept from the page (it was part of a
    /// combination); its release is kept from it too.
    swallowed: [bool; 2],
}

impl CaptureState {
    /// Follow the page's capture (`now`); the number of the capture under
    /// way (`None`: none).
    pub fn follow(&mut self, now: Option<Function>) -> Option<u32> {
        if now != self.function {
            self.function = now;
            if now.is_some() {
                self.id = self.id.wrapping_add(1);
            }
        }
        self.function.map(|_| self.id)
    }

    /// The function being set by capture `id`, if that is the one under
    /// way.
    pub fn function(&self, id: u32) -> Option<Function> {
        self.function.filter(|_| id == self.id)
    }

    /// Take out of `raw` what the pages must not see: during a capture
    /// (`active`) the keyboard's events (Escape closes no panel, Tab moves
    /// no focus) and the middle and side buttons, and the left or right
    /// button pressed while the capture holds a key (`holding`), with its
    /// release, so the click does not cancel the capture.
    pub fn filter(&mut self, raw: &mut egui::RawInput, active: bool, holding: bool) {
        let swallowed = &mut self.swallowed;
        raw.events.retain(|e| match e {
            egui::Event::Key { .. }
            | egui::Event::Text(_)
            | egui::Event::Cut
            | egui::Event::Copy
            | egui::Event::Paste(_)
            | egui::Event::PasteImage(_) => !active,
            egui::Event::PointerButton {
                button, pressed, ..
            } => {
                let side = match button {
                    egui::PointerButton::Primary => 0,
                    egui::PointerButton::Secondary => 1,
                    _ => return !active,
                };
                if *pressed && active && holding {
                    swallowed[side] = true;
                    false
                } else if !*pressed && swallowed[side] {
                    swallowed[side] = false;
                    false
                } else {
                    true
                }
            }
            _ => true,
        });
    }
}

// ---------------------------------------------------------------------------
// The thread that reads the keys
// ---------------------------------------------------------------------------

/// What the thread is told to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The bound keys (empty: none, and the keyboard is not read unless a
    /// key is being set).
    pub keys: Vec<(Function, Chord)>,
    /// The keys count whatever window is in front.
    pub everywhere: bool,
    /// A text field of ds3sm has the keyboard: nothing fires.
    pub quiet: bool,
    /// A key is being set: the capture's number. Nothing fires meanwhile.
    pub capture: Option<u32>,
}

enum Order {
    Plan(Plan),
    Quit,
}

/// What the thread tells the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A hotkey was pressed.
    Fired(Function),
    /// Capture `.0` ended.
    Captured(u32, Captured),
}

/// The window's handle on the thread. Dropping it ends the thread, which
/// undoes every registration first.
pub struct Hotkeys {
    orders: Sender<Order>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    events: Receiver<Event>,
    /// Windows refused to deliver the input the plan needs.
    failed: Arc<AtomicBool>,
    /// The capture holds at least one key.
    holding: Arc<AtomicBool>,
    /// The last plan sent.
    sent: Plan,
}

impl Hotkeys {
    /// Start the thread. `ctx` is asked for a frame when a key fires, a
    /// capture ends or the registration fails. `None` if the thread could
    /// not be started.
    pub fn start(ctx: egui::Context) -> Option<Hotkeys> {
        let (orders, orders_rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let (id_tx, id_rx) = mpsc::sync_channel(1);
        let failed = Arc::new(AtomicBool::new(false));
        let holding = Arc::new(AtomicBool::new(false));
        let shared = Shared {
            events: events_tx,
            failed: Arc::clone(&failed),
            holding: Arc::clone(&holding),
            ctx,
        };
        let thread = std::thread::Builder::new()
            .name("gui-hotkeys".into())
            .spawn(move || {
                // The thread's message queue exists from its first look at
                // it; only then can the window post to it.
                let mut msg = MSG::default();
                // SAFETY: `msg` is a local the call writes into; nothing is
                // taken off the queue.
                let id = unsafe {
                    let _ = PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE);
                    GetCurrentThreadId()
                };
                if id_tx.send(id).is_ok() {
                    run(&orders_rx, &shared);
                }
            })
            .ok()?;
        let thread_id = id_rx.recv().ok()?;
        Some(Hotkeys {
            orders,
            thread_id,
            thread: Some(thread),
            events,
            failed,
            holding,
            sent: Plan::default(),
        })
    }

    /// Tell the thread the plan, when it changed.
    pub fn plan(&mut self, plan: Plan) {
        if plan == self.sent {
            return;
        }
        self.sent = plan.clone();
        if self.orders.send(Order::Plan(plan)).is_ok() {
            self.wake();
        }
    }

    /// Wake the thread to read its orders.
    fn wake(&self) {
        // SAFETY: a plain call with plain values; a thread that has ended
        // makes it fail, which is harmless.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0));
        }
    }

    /// What happened since the last call.
    pub fn events(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    /// Windows refused to deliver the keys (nothing fires).
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// The capture under way holds at least one key.
    pub fn holding(&self) -> bool {
        self.holding.load(Ordering::Relaxed)
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        let _ = self.orders.send(Order::Quit);
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the thread shares with the window.
struct Shared {
    events: Sender<Event>,
    failed: Arc<AtomicBool>,
    holding: Arc<AtomicBool>,
    ctx: egui::Context,
}

/// HID usages of the generic desktop page (1): the mouse and the keyboard.
const USAGE_MOUSE: u16 = 2;
const USAGE_KEYBOARD: u16 = 6;

/// The thread's message-only window and which devices deliver to it.
/// Dropped, it undoes the registrations and the window, also on a panic.
struct Devices {
    window: Option<HWND>,
    keyboard: bool,
    mouse: bool,
}

impl Devices {
    fn new() -> Devices {
        // SAFETY: a system window class, no parameters; the window lives on
        // this thread until `drop`.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .ok();
        Devices {
            window,
            keyboard: false,
            mouse: false,
        }
    }

    /// Have the keyboard's and the mouse's input delivered, or not; returns
    /// whether that is now so.
    fn set(&mut self, keyboard: bool, mouse: bool) -> bool {
        let mut list = [RAWINPUTDEVICE::default(); 2];
        let mut n = 0;
        for (want, have, usage) in [
            (keyboard, self.keyboard, USAGE_KEYBOARD),
            (mouse, self.mouse, USAGE_MOUSE),
        ] {
            if want == have {
                continue;
            }
            let (flags, target) = match (want, self.window) {
                (true, Some(window)) => (RIDEV_INPUTSINK, window),
                (true, None) => return false,
                (false, _) => (RIDEV_REMOVE, HWND::default()),
            };
            list[n] = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: usage,
                dwFlags: flags,
                hwndTarget: target,
            };
            n += 1;
        }
        if n == 0 {
            return true;
        }
        // SAFETY: a slice of plain structures and their size.
        let done = unsafe {
            RegisterRawInputDevices(&list[..n], size_of::<RAWINPUTDEVICE>() as u32).is_ok()
        };
        if done {
            self.keyboard = keyboard;
            self.mouse = mouse;
        }
        done
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        let _ = self.set(false, false);
        if let Some(window) = self.window.take() {
            // SAFETY: the window was made by this thread.
            unsafe {
                let _ = DestroyWindow(window);
            }
        }
    }
}

/// Which window is in front, remembered by process: whether it is the
/// game's is asked of Windows only when another process comes to the front.
#[derive(Default)]
struct Front {
    pid: u32,
    game: bool,
}

/// The process of the window in front (0: none).
fn front_pid() -> u32 {
    let mut pid = 0u32;
    // SAFETY: plain calls; `pid` is a local written by the second.
    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return 0;
        }
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    pid
}

/// Whether ds3sm's own window is in front.
fn own_front() -> bool {
    let pid = front_pid();
    // SAFETY: a plain call.
    pid != 0 && pid == unsafe { GetCurrentProcessId() }
}

impl Front {
    /// Whether the window in front is ds3sm's or the game's.
    fn counts(&mut self) -> bool {
        let pid = front_pid();
        // SAFETY: a plain call.
        if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
            return pid != 0;
        }
        if pid != self.pid {
            self.pid = pid;
            self.game = is_game(pid);
        }
        self.game
    }
}

/// Whether process `pid` is the game: its file is the game's.
fn is_game(pid: u32) -> bool {
    crate::borderless::exe_path(pid).is_some_and(|path| {
        std::path::Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(crate::win::DS3_EXE))
    })
}

/// Whether key `vk` is down now, asked of Windows once (either Win key for
/// Win).
fn still_down(vk: u16) -> bool {
    let down = |vk: u16| {
        // SAFETY: a plain call with a plain value.
        unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
    };
    down(vk) || (vk == VK_WIN && down(VK_RWIN))
}

/// The thread's state.
struct Worker<'a> {
    shared: &'a Shared,
    plan: Plan,
    devices: Devices,
    matcher: Matcher,
    /// The keys a capture has collected.
    held: Chord,
    front: Front,
}

impl Worker<'_> {
    /// Follow a new plan: the devices it needs, a fresh set of keys down.
    fn follow(&mut self, next: Plan) {
        let capture = next.capture.is_some();
        let keyboard = capture || !next.keys.is_empty();
        let mouse = capture || next.keys.iter().any(|(_, c)| c.has_mouse());
        let ok = self.devices.set(keyboard, mouse);
        if self.shared.failed.swap(!ok, Ordering::Relaxed) != !ok {
            self.shared.ctx.request_repaint();
        }
        // A new capture starts empty; new keys or a new registration start
        // with no key down.
        if next.capture != self.plan.capture {
            self.held = Chord::EMPTY;
            self.shared.holding.store(false, Ordering::Relaxed);
        }
        if next.keys != self.plan.keys || next.capture != self.plan.capture {
            self.matcher = Matcher::new(next.keys.clone());
        }
        self.plan = next;
    }

    /// One Raw Input message.
    fn input(&mut self, lparam: LPARAM) {
        let mut raw = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        // SAFETY: `raw` is a buffer of `size` bytes on this stack; the
        // handle comes with the WM_INPUT message being handled.
        let got = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as _),
                RID_INPUT,
                Some((&raw mut raw).cast()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if got == 0 || got == u32::MAX {
            return;
        }
        changes(&raw, |vk, pressed| self.key(vk, pressed));
    }

    /// One key going down or up.
    fn key(&mut self, vk: u16, pressed: bool) {
        if let Some(id) = self.plan.capture {
            let got = capture_step(&mut self.held, vk, pressed);
            self.shared
                .holding
                .store(!self.held.is_empty(), Ordering::Relaxed);
            // A capture counts only with ds3sm in front.
            if let Some(got) = got.filter(|_| own_front()) {
                let _ = self.shared.events.send(Event::Captured(id, got));
                self.shared.ctx.request_repaint();
            }
            return;
        }
        let Some(f) = self.matcher.key(vk, pressed, &mut still_down) else {
            return;
        };
        if self.plan.quiet || !(self.plan.everywhere || self.front.counts()) {
            return;
        }
        let _ = self.shared.events.send(Event::Fired(f));
        self.shared.ctx.request_repaint();
    }
}

/// The thread: follow the orders, read the keys while the plan needs them,
/// pass on what they do.
fn run(orders: &Receiver<Order>, shared: &Shared) {
    let mut worker = Worker {
        shared,
        plan: Plan::default(),
        devices: Devices::new(),
        matcher: Matcher::new(Vec::new()),
        held: Chord::EMPTY,
        front: Front::default(),
    };
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a local the call writes into; it waits for the
        // next message of this thread or its window, with no timeout.
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 == 0 || got.0 == -1 {
            return;
        }
        match msg.message {
            WM_APP => loop {
                match orders.try_recv() {
                    Ok(Order::Plan(next)) => {
                        if next != worker.plan {
                            worker.follow(next);
                        }
                    }
                    Ok(Order::Quit) | Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => break,
                }
            },
            WM_INPUT => {
                worker.input(msg.lParam);
                // SAFETY: the message just taken; Windows' own handling
                // frees the input's data.
                unsafe {
                    DispatchMessageW(&msg);
                }
            }
            _ => {
                // SAFETY: as above.
                unsafe {
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(text: &str) -> Chord {
        Chord::parse(text).unwrap()
    }

    fn of(keys: &[u16]) -> Chord {
        let mut c = Chord::EMPTY;
        for k in keys {
            let _ = c.insert(*k);
        }
        c
    }

    #[test]
    fn every_key_reads_back_as_written() {
        let codes: Vec<u16> = all_keys().collect();
        assert_eq!(
            codes.len(),
            4 + 26 + 10 + 12 + 10 + OTHER_KEYS.len() + MOUSE.len()
        );
        for vk in codes {
            let name = key_name(vk).unwrap();
            assert_eq!(key_named(&name), Some(vk), "{name}");
            for c in [
                of(&[VK_CONTROL, VK_ALT, vk]),
                of(&[VK_SHIFT, VK_WIN, vk]),
                of(&[0x43, vk]),
                of(&[vk]),
            ] {
                if c.only_clicks() {
                    continue;
                }
                assert_eq!(Chord::parse(&c.to_string()), Ok(c), "{c}");
            }
        }
        // Texts the earlier version wrote read as before.
        for (_, text) in SUGGESTED {
            assert_eq!(chord(text).to_string(), *text);
        }
        assert_eq!(chord("Ctrl+Alt+L").to_string(), "Ctrl+Alt+L");
        assert_eq!(
            chord(" shift + ctrl + page up").to_string(),
            "Ctrl+Shift+Page Up"
        );
        assert_eq!(chord("CONTROL+numpad3").to_string(), "Ctrl+Numpad 3");
        assert_eq!(chord("windows+shift+F1").to_string(), "Shift+Win+F1");
        assert_eq!(chord("F12").to_string(), "F12");
        assert_eq!(chord("Alt+\\"), of(&[VK_ALT, 0xDC]));
        assert_eq!(chord("Ctrl+-"), of(&[VK_CONTROL, 0xBD]));
        // Ordinary keys and mouse buttons.
        assert_eq!(chord("1+c").to_string(), "C+1");
        assert_eq!(chord("mouse4").to_string(), "Mouse 4");
        assert_eq!(chord("mouse 5 + c").to_string(), "C+Mouse 5");
        assert_eq!(
            chord("Mouse 5+Shift+Ctrl").to_string(),
            "Ctrl+Shift+Mouse 5"
        );
        assert_eq!(chord("C+Mouse left").to_string(), "C+Mouse left");
        assert_eq!(chord("numpad 1").to_string(), "Numpad 1");
        assert_eq!(chord("Esc+Ctrl").to_string(), "Ctrl+Esc");
    }

    #[test]
    fn chords_are_sets() {
        assert_eq!(chord("Shift+Ctrl+L"), chord("Ctrl+Shift+L"));
        assert_eq!(chord("1+C"), chord("C+1"));
        assert_ne!(chord("C+1"), chord("1"));
        assert_eq!(chord("Ctrl+Alt+Shift+L").keys().len(), 4);
        assert!(chord("C+Mouse 4").has_mouse());
        assert!(!chord("Ctrl+Alt+L").has_mouse());
        let mut c = chord("Ctrl+Alt+Shift+L");
        assert!(!c.insert(0x41), "full");
        let mut c2 = chord("C");
        assert!(!c2.insert(0x43), "already there");
        c = chord("A");
        assert!(c.insert(VK_CONTROL));
        assert_eq!(c.to_string(), "Ctrl+A");
    }

    #[test]
    fn a_key_that_cannot_be_read_is_an_error() {
        for bad in [
            "",
            "  ",
            "Ctrl+Ctrl+L",
            "Ctrl+Control+L",
            "C+c",
            "Ctrl++",
            "Hyper+L",
            "F13",
            "Numpad 10",
            "Escape",
            "Mouse 6",
            "Mouse left",
            "Mouse right+Mouse left",
            "Ctrl+Alt+Shift+Win+L",
            "A+B+C+D+E",
        ] {
            assert!(Chord::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(key_name(0x07), None);
        // Modifiers alone are a set of keys too.
        assert_eq!(chord("Ctrl+Alt").to_string(), "Ctrl+Alt");
    }

    #[test]
    fn function_names_are_unique_and_read_back() {
        let names: Vec<String> = Function::ALL.iter().map(|f| f.name()).collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        for f in Function::ALL {
            assert_eq!(Function::from_name(&f.name()), Some(*f));
        }
        assert_eq!(Function::from_name("expand_6"), None);
        assert_eq!(Function::Details(2).name(), "details_2");
        assert_eq!(Function::Expand(3).label(), "Expand player 3");
        // Every function has a suggested key, none twice, each readable;
        // but the overlay's, which stays unset until the user picks one.
        let mut h = HotkeySettings::default();
        use_suggested(&mut h);
        assert_eq!(bindings(&h.keys).len(), Function::ALL.len() - 1);
        assert_eq!(SUGGESTED.len(), Function::ALL.len() - 1);
        assert!(SUGGESTED.iter().all(|(f, _)| *f != Function::Overlay));
    }

    #[test]
    fn bindings_skip_unknown_names_bad_keys_and_repeats() {
        let keys: BTreeMap<String, String> = [
            ("details_1", "Ctrl+Alt+1"),
            ("expand_1", "Alt+Ctrl+1"),
            ("expand_2", "Ctrl+Hyper+2"),
            ("made_up", "F2"),
            ("close_panel", "ctrl+alt+x"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        // Expand 1 comes before Details 1 on the page, so it keeps the key.
        assert_eq!(
            bindings(&keys),
            [
                (Function::Expand(1), chord("Ctrl+Alt+1")),
                (Function::ClosePanel, chord("Ctrl+Alt+X")),
            ]
        );
        // Kept until the texts change.
        let mut kept = Bindings::default();
        assert_eq!(kept.of(&keys), bindings(&keys).as_slice());
        let mut other = keys.clone();
        other.insert("close_panel".into(), "F7".into());
        assert_eq!(kept.of(&other), bindings(&other).as_slice());
        assert_eq!(kept.of(&keys), bindings(&keys).as_slice());
    }

    #[test]
    fn a_key_given_twice_moves_to_the_new_function() {
        let mut h = HotkeySettings::default();
        use_suggested(&mut h);
        h.keys.insert("made_up".into(), "F2".into());
        let lost = set_key(&mut h, Function::ClosePanel, Some(chord("1+D")));
        assert_eq!(lost, [Function::Details(1)]);
        assert_eq!(key_of(&h, Function::ClosePanel), Some(chord("D+1")));
        assert_eq!(h.keys["close_panel"], "D+1");
        assert_eq!(key_of(&h, Function::Details(1)), None);
        assert!(set_key(&mut h, Function::ClosePanel, None).is_empty());
        assert_eq!(key_of(&h, Function::ClosePanel), None);
        // Clearing all keeps what this build doesn't know.
        clear_all(&mut h);
        assert_eq!(h.keys.len(), 1);
        assert!(bindings(&h.keys).is_empty());
    }

    const C: u16 = 0x43;
    const ONE: u16 = 0x31;
    const W: u16 = 0x57;

    #[test]
    fn a_press_fires_the_largest_hotkey_it_completes_once() {
        let mut m = Matcher::new(vec![
            (Function::Expand(1), chord("1")),
            (Function::Details(1), chord("C+1")),
            (Function::ShowHide, chord("C+Mouse 4")),
        ]);
        let mut all_down = |_| true;
        // "1" alone, while an unbound key is held: it fires, once.
        assert_eq!(m.key(W, true, &mut all_down), None);
        assert_eq!(m.key(ONE, true, &mut all_down), Some(Function::Expand(1)));
        assert_eq!(m.key(ONE, true, &mut all_down), None, "a repeat");
        assert_eq!(m.key(ONE, false, &mut all_down), None);
        // An unbound key is never kept.
        assert!(!m.down.contains(&W));
        // C then 1: only C+1 fires.
        assert_eq!(m.key(C, true, &mut all_down), None);
        assert_eq!(m.key(ONE, true, &mut all_down), Some(Function::Details(1)));
        assert_eq!(m.key(ONE, false, &mut all_down), None);
        assert_eq!(m.key(0x05, true, &mut all_down), Some(Function::ShowHide));
        assert_eq!(m.key(0x05, false, &mut all_down), None);
        assert_eq!(m.key(C, false, &mut all_down), None);
        assert!(m.down.is_empty());
    }

    #[test]
    fn a_key_let_go_unseen_is_dropped_when_confirmed() {
        let mut m = Matcher::new(vec![
            (Function::Expand(1), chord("1")),
            (Function::Details(1), chord("C+1")),
        ]);
        let mut asked = Vec::new();
        assert_eq!(m.key(C, true, &mut |_| true), None);
        // C's release was missed: confirming it finds it up, so "1" fires.
        let mut c_up = |k| {
            asked.push(k);
            k != C
        };
        assert_eq!(m.key(ONE, true, &mut c_up), Some(Function::Expand(1)));
        assert_eq!(asked, [C]);
        assert_eq!(m.down, [ONE]);
    }

    #[test]
    fn a_capture_takes_the_keys_held_when_the_first_is_let_go() {
        let run = |steps: &[(u16, bool)]| {
            let mut held = Chord::EMPTY;
            let mut out = None;
            for (vk, pressed) in steps {
                if let Some(got) = capture_step(&mut held, *vk, *pressed) {
                    out = Some(got);
                    break;
                }
            }
            out
        };
        assert_eq!(
            run(&[(C, true), (ONE, true), (ONE, false)]),
            Some(Captured::Key(chord("C+1")))
        );
        assert_eq!(
            run(&[
                (VK_CONTROL, true),
                (VK_ALT, true),
                (0x4C, true),
                (VK_CONTROL, false)
            ]),
            Some(Captured::Key(chord("Ctrl+Alt+L")))
        );
        assert_eq!(
            run(&[(VK_ESCAPE, true), (VK_ESCAPE, false)]),
            Some(Captured::Cancel)
        );
        assert_eq!(
            run(&[(VK_BACK, true), (VK_BACK, false)]),
            Some(Captured::Clear)
        );
        assert_eq!(
            run(&[(VK_CONTROL, true), (VK_ESCAPE, true), (VK_ESCAPE, false)]),
            Some(Captured::Key(chord("Ctrl+Esc")))
        );
        // A lone left or right click is not taken; with a key it is.
        assert_eq!(
            run(&[(VK_LBUTTON, true), (VK_LBUTTON, false), (VK_RBUTTON, true)]),
            None
        );
        assert_eq!(
            run(&[(C, true), (VK_LBUTTON, true), (VK_LBUTTON, false)]),
            Some(Captured::Key(chord("C+Mouse left")))
        );
        assert_eq!(
            run(&[(0x05, true), (0x05, false)]),
            Some(Captured::Key(chord("Mouse 4")))
        );
        // A key no hotkey can use, or let go of without being taken, is
        // passed over; a fifth key is not taken.
        assert_eq!(
            run(&[
                (0x91, true),
                (0x91, false),
                (W, false),
                (0x70, true),
                (0x70, false)
            ]),
            Some(Captured::Key(chord("F1")))
        );
        assert_eq!(
            run(&[
                (0x41, true),
                (0x42, true),
                (0x43, true),
                (0x44, true),
                (0x45, true),
                (0x41, false)
            ]),
            Some(Captured::Key(chord("A+B+C+D")))
        );
    }

    fn keyboard(vk: u16, flags: u32) -> RAWINPUT {
        let mut raw = RAWINPUT::default();
        raw.header.dwType = RIM_TYPEKEYBOARD.0;
        raw.data.keyboard.VKey = vk;
        raw.data.keyboard.Flags = flags as u16;
        raw
    }

    fn mouse(flags: u16) -> RAWINPUT {
        let mut raw = RAWINPUT::default();
        raw.header.dwType = RIM_TYPEMOUSE.0;
        raw.data.mouse.Anonymous.Anonymous.usButtonFlags = flags;
        raw
    }

    fn changes_of(raw: &RAWINPUT) -> Vec<(u16, bool)> {
        let mut out = Vec::new();
        changes(raw, |vk, pressed| out.push((vk, pressed)));
        out
    }

    #[test]
    fn raw_input_becomes_key_changes() {
        assert_eq!(changes_of(&keyboard(0x43, 0)), [(C, true)]);
        assert_eq!(changes_of(&keyboard(0x43, RI_KEY_BREAK)), [(C, false)]);
        // Left and right are one key.
        assert_eq!(changes_of(&keyboard(0xA3, 0)), [(VK_CONTROL, true)]);
        assert_eq!(changes_of(&keyboard(VK_RWIN, RI_KEY_E0)), [(VK_WIN, true)]);
        assert_eq!(changes_of(&keyboard(0xA1, 0)), [(VK_SHIFT, true)]);
        // Made-up keys are not.
        assert!(changes_of(&keyboard(VK_SHIFT, RI_KEY_E0)).is_empty());
        assert!(changes_of(&keyboard(VK_CONTROL, RI_KEY_E1)).is_empty());
        assert!(changes_of(&keyboard(0xFF, 0)).is_empty());
        // A move gives nothing; one message can carry several buttons.
        assert!(changes_of(&mouse(0)).is_empty());
        assert!(changes_of(&mouse(0x400)).is_empty(), "the wheel");
        assert_eq!(
            changes_of(&mouse(0x0001 | 0x0008 | 0x0040 | 0x0200)),
            [
                (VK_LBUTTON, true),
                (VK_RBUTTON, false),
                (0x05, true),
                (0x06, false)
            ]
        );
    }

    #[test]
    fn a_capture_keeps_its_events_from_the_page() {
        let key = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let button = |button, pressed| egui::Event::PointerButton {
            pos: egui::Pos2::ZERO,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let left = |pressed| button(egui::PointerButton::Primary, pressed);
        let raw = |events: Vec<egui::Event>| egui::RawInput {
            events,
            ..Default::default()
        };
        let mut s = CaptureState::default();
        assert_eq!(s.follow(Some(Function::ShowHide)), Some(1));
        assert_eq!(s.follow(Some(Function::ShowHide)), Some(1));
        assert_eq!(s.function(1), Some(Function::ShowHide));
        assert_eq!(s.function(0), None);
        // During a capture: no keyboard, no middle button; a lone click
        // reaches the page.
        let mut r = raw(vec![
            key.clone(),
            egui::Event::Text("a".into()),
            button(egui::PointerButton::Middle, true),
            left(true),
            left(false),
        ]);
        s.filter(&mut r, true, false);
        assert_eq!(r.events, [left(true), left(false)]);
        // A click with a key held is kept from it, release too, even after
        // the capture ended.
        let mut r = raw(vec![left(true)]);
        s.filter(&mut r, true, true);
        assert!(r.events.is_empty());
        let mut r = raw(vec![left(false), left(true)]);
        s.filter(&mut r, false, false);
        assert_eq!(r.events, [left(true)]);
        // With no capture everything passes.
        let mut r = raw(vec![key.clone()]);
        s.filter(&mut r, false, false);
        assert_eq!(r.events, [key]);
        assert_eq!(s.follow(None), None);
        assert_eq!(s.follow(Some(Function::ShowHide)), Some(2));
    }

    #[test]
    fn the_thread_starts_and_ends_cleanly() {
        let ctx = egui::Context::default();
        let mut keys = Hotkeys::start(ctx).unwrap();
        // Nothing to read: nothing is registered or reported.
        keys.plan(Plan::default());
        assert!(keys.events().is_empty());
        assert!(!keys.failed());
        assert!(!keys.holding());
        drop(keys);
    }
}
