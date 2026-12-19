//! The keeper: the ds3sm the user starts, which only starts the window as
//! a second ds3sm, waits for it to close, and starts the next one when the
//! window asked for that (the game closed, or "Restart ds3sm").
//!
//! Why a second process. Steam counts every program that named the game
//! through its library as the game, until that program ends. It also puts
//! its overlay into such a program, and the overlay puts itself into every
//! program that one starts, as part of the same game. So a window that
//! started its own successor when the game closed handed Steam's hold on:
//! Steam went on showing the game as running, with the closed window's
//! process as the game (Steam's logs showed its overlay started again and
//! again for a process that no longer existed).
//!
//! The keeper never touches Steam's library, so nothing of Steam's is in
//! it, and what it starts is no part of any game: a window started by the
//! keeper is counted by Steam only from the moment it names the game
//! itself, and no longer once it has closed.
//!
//! The window tells the keeper what it wants through its exit code
//! ([`Next`]). The keeper does nothing else: no settings, no window of its
//! own, and no files but an entry in the crash log when Windows had to
//! stop the window (`crashlog::ended`). Besides that it keeps ds3sm to one
//! copy and clears what a window stopped hard left behind (`startup`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

/// Marks the process as a window started by a keeper; the keeper's process
/// ID follows the `=`.
const WINDOW: &str = "--window=";

/// The exit code of a window whose monitor had not finished when it
/// closed (`gui::STOP_WAIT`), so its firewall rules or capture may still be
/// there: the keeper clears them, as after a crash, and ends quietly. Not a
/// crash for the crash log (that counts codes from `0xC000_0000` up).
const UNFINISHED: i32 = 0x4453_0010;

/// What the keeper does after the window has closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// "Restart ds3sm": a window started as the first one was.
    Restart,
    /// The game closed: a window that waits for the game, opened without
    /// taking the front, minimised if the one before it was.
    AfterGame { minimised: bool },
}

impl Next {
    /// The window's exit code that asks for this. Far from the codes
    /// Windows and Rust use (0, 1, 101, `0xC000_0000` and up), so a window
    /// that ended any other way is never started again.
    const fn code(self) -> i32 {
        match self {
            Next::Restart => 0x4453_0001,
            Next::AfterGame { minimised: false } => 0x4453_0002,
            Next::AfterGame { minimised: true } => 0x4453_0003,
        }
    }

    fn from_code(code: i32) -> Option<Next> {
        [
            Next::Restart,
            Next::AfterGame { minimised: false },
            Next::AfterGame { minimised: true },
        ]
        .into_iter()
        .find(|n| n.code() == code)
    }

    /// The arguments that tell the next window how it was started.
    fn args(self) -> &'static [&'static str] {
        match self {
            Next::Restart => &[],
            Next::AfterGame { minimised: false } => &[super::AFTER_GAME],
            Next::AfterGame { minimised: true } => &[super::AFTER_GAME, super::MINIMISED],
        }
    }
}

/// Whether this process is a window started by a keeper, from its own
/// arguments.
pub fn is_window() -> bool {
    std::env::args().skip(1).any(|a| a.starts_with(WINDOW))
}

/// Be the keeper: start the window, wait, start the next one for as long
/// as the closing window asks for one. Returns the exit code to end with,
/// or `None` when no window could be started at all (the caller then shows
/// the window itself, as ds3sm did before there was a keeper).
pub fn keep() -> Option<i32> {
    // One ds3sm at a time; a second one only brings the first one's window
    // forward and ends (`startup` says why).
    if !super::startup::claim() {
        return Some(0);
    }
    super::startup::sweep();
    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    // What the user gave, without what only a keeper gives.
    let own: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != super::AFTER_GAME && a != super::MINIMISED)
        .collect();
    let window = format!("{WINDOW}{}", std::process::id());
    let mut next: Option<Next> = None;
    loop {
        // The same working folder (so the same data folder), the same
        // rights and the keeper's environment, which Steam never changed.
        let started = std::process::Command::new(&exe)
            .arg(&window)
            .args(&own)
            .args(next.map_or(&[][..], Next::args))
            .spawn();
        let mut child = match started {
            Ok(child) => child,
            // The first window: the caller shows it. A later one: nothing
            // is left to show the failure in.
            Err(_) => return next.map(|_| 1),
        };
        let code = match child.wait() {
            Ok(status) => status.code().unwrap_or(1),
            Err(_) => return Some(1),
        };
        // A window that Windows had to stop could write nothing itself.
        super::crashlog::ended(code);
        if ended_badly(code) {
            super::startup::clean_after_crash();
        }
        next = Next::from_code(code);
        if next.is_none() {
            return Some(own_code(code));
        }
    }
}

/// Whether a window that ended with `code` may have left firewall rules or
/// a capture behind: anything but an ordinary close (0) or a request for
/// the next window, which both come after the monitor has cleaned up. A
/// window ended from Task Manager has code 1, a panic 101, a crash a code
/// from `0xC000_0000` up.
fn ended_badly(code: i32) -> bool {
    code != 0 && Next::from_code(code).is_none()
}

/// The keeper's own exit code after a window that asked for no next one
/// ended with `code`: the window's, but 0 for one whose monitor had not
/// finished ([`UNFINISHED`]), which is no failure of the user's.
fn own_code(code: i32) -> i32 {
    if code == UNFINISHED { 0 } else { code }
}

/// The keeper's process, opened when this window started (so the process
/// ID is surely the keeper's); 0 when there is none.
static KEEPER: OnceLock<usize> = OnceLock::new();

/// In a window: remember the keeper named in the arguments. Called once,
/// first thing, while the keeper is certainly still there.
pub fn attach() {
    let pid = std::env::args()
        .skip(1)
        .find_map(|a| a.strip_prefix(WINDOW)?.parse::<u32>().ok());
    let handle = pid.and_then(|pid| {
        // SAFETY: a plain call; the right asked for only allows waiting
        // for the process to end.
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok() }
    });
    // Kept for the life of the process and closed by Windows at its end.
    let _ = KEEPER.set(handle.map_or(0, |h| h.0 as usize));
}

/// Whether a keeper is waiting for this window to close.
fn kept() -> bool {
    match KEEPER.get().copied() {
        None | Some(0) => false,
        Some(handle) => {
            let handle = windows::Win32::Foundation::HANDLE(handle as *mut core::ffi::c_void);
            // SAFETY: the handle was opened by `attach` and is never
            // closed; a wait of no time only asks whether the process
            // has ended.
            unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT }
        }
    }
}

/// What this window asks of the keeper when it has closed; 0: nothing.
static WANTED: AtomicI32 = AtomicI32::new(0);

/// Ask the keeper for `next` once this window has closed. False when no
/// keeper is waiting (a window started without one, or the keeper was
/// ended): nothing is asked and the caller does what it can itself.
pub fn ask(next: Next) -> bool {
    if !kept() {
        return false;
    }
    WANTED.store(next.code(), Ordering::SeqCst);
    true
}

/// The window closed before its monitor had finished: ask the keeper to
/// clear what the monitor may have left. False when no keeper is waiting:
/// the caller cleans up itself.
pub fn ask_clean_up() -> bool {
    if !kept() {
        return false;
    }
    WANTED.store(UNFINISHED, Ordering::SeqCst);
    true
}

/// End a window's process, the window closed and the monitor stopped:
/// with the code that tells the keeper what was asked, if anything was.
pub fn finish() {
    let code = WANTED.load(Ordering::SeqCst);
    if code != 0 {
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_name_what_comes_next() {
        for next in [
            Next::Restart,
            Next::AfterGame { minimised: false },
            Next::AfterGame { minimised: true },
        ] {
            assert_eq!(Next::from_code(next.code()), Some(next));
        }
        // An ordinary close, an error, a panic, a crash, Steam's "Stop".
        for code in [0, 1, 101, -1, 0xC000_0005_u32 as i32] {
            assert_eq!(Next::from_code(code), None);
        }
    }

    #[test]
    fn only_a_window_that_ended_badly_is_cleaned_up_after() {
        for code in [1, 101, -1, 0xC000_0005_u32 as i32] {
            assert!(ended_badly(code), "{code:#x}");
        }
        assert!(!ended_badly(0));
        // A window whose monitor had not finished is cleaned up after,
        // and the keeper then ends as after an ordinary close.
        assert!(ended_badly(UNFINISHED));
        assert_eq!(Next::from_code(UNFINISHED), None);
        assert_eq!(own_code(UNFINISHED), 0);
        assert_eq!(own_code(101), 101);
        assert_eq!(own_code(0), 0);
        // Nor is it a crash for the crash log.
        assert!(super::super::crashlog::ended_body(UNFINISHED).is_none());
        for next in [
            Next::Restart,
            Next::AfterGame { minimised: false },
            Next::AfterGame { minimised: true },
        ] {
            assert!(!ended_badly(next.code()));
        }
    }

    #[test]
    fn the_next_window_is_told_how_it_was_started() {
        assert!(Next::Restart.args().is_empty());
        assert_eq!(
            Next::AfterGame { minimised: false }.args(),
            [super::super::AFTER_GAME]
        );
        assert_eq!(
            Next::AfterGame { minimised: true }.args(),
            [super::super::AFTER_GAME, super::super::MINIMISED]
        );
    }

    #[test]
    fn a_window_without_a_keeper_asks_nothing() {
        // The test program was started by no keeper.
        attach();
        assert!(!ask(Next::Restart));
        assert!(!ask_clean_up());
        assert_eq!(WANTED.load(Ordering::SeqCst), 0);
    }
}
