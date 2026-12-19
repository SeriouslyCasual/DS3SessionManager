//! What the ds3sm the user starts does around its window: make sure it is
//! the only ds3sm ([`claim`]), clear what a ds3sm that was stopped hard left
//! behind ([`sweep`], [`clean_after_crash`]), and say so when the window
//! could not open ([`tell_failure`]).
//!
//! Why only one. A second ds3sm would start a second monitor, and each
//! monitor's start deletes every firewall rule of ds3sm's names, the first
//! one's included, which that one never adds again: an enforced block or a
//! "leave session" would end unseen. The keeper (`keeper.rs`) holds a named
//! mutex for its whole life; the windows it starts take none.
//!
//! Why sweep at the keeper's start. The "leave session" rule blocks all of
//! Steam's peer-to-peer traffic. A ds3sm ended from Task Manager, by a crash or by a power
//! cut while one existed left Steam without multiplayer until a later
//! monitor met the game and Steam. Once the keeper holds the mutex no other
//! ds3sm window owns rules, so every leftover can go before the first
//! window opens.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, WAIT_ABANDONED, WAIT_EVENT, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, IsIconic, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    MessageBoxW, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::PCWSTR;

use crate::firewall::{ENFORCE_RULE_NAME, LEAVE_CMD_RULE_NAME, LEAVE_RULE_NAME};

/// The mutex the keeper holds. `Local\`: one ds3sm per Windows session.
const MUTEX: &str = r"Local\ds3sm-keeper";

/// How long a new ds3sm waits for the one before it to end. "Restart as
/// administrator" starts the new ds3sm while the old window is still
/// closing (and its keeper still holds the mutex); a ds3sm without a
/// keeper starts its successor just before it ends. Both are gone within a
/// few seconds.
const WAIT: Duration = Duration::from_secs(8);

/// Every firewall rule name ds3sm creates: block enforcement, the
/// monitor's "leave session" and `ds3sm-cli leave`.
const LEFTOVER_RULES: [&str; 3] = [ENFORCE_RULE_NAME, LEAVE_RULE_NAME, LEAVE_CMD_RULE_NAME];

/// Become the one ds3sm of this Windows session. False when another one
/// runs: its window has been brought to the front, and this process should
/// end quietly. Called by the keeper only, first thing; the mutex is held
/// until the process ends.
pub fn claim() -> bool {
    let held = take(MUTEX, Duration::ZERO).or_else(|| {
        // Show the user the one that runs at once, then give it time to
        // end in case it is on its way out (a restart).
        front_other();
        take(MUTEX, WAIT)
    });
    match held {
        Some(held) => {
            // Never released by hand: Windows releases it when this process
            // ends, however it ends (the next ds3sm then reads "abandoned",
            // which is as good as free).
            std::mem::forget(held);
            true
        }
        None => false,
    }
}

/// A named mutex this thread owns; released and closed when dropped. No
/// handle (invalid) when the mutex could not be made at all.
struct Held(HANDLE);

impl Drop for Held {
    fn drop(&mut self) {
        if self.0.is_invalid() {
            return;
        }
        // SAFETY: the handle came from `CreateMutexW` and this thread owns
        // the mutex (the wait in `take` gave it).
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Whether a wait on a mutex gave it to the caller: free, or left by a
/// process that ended while holding it.
fn owned(wait: WAIT_EVENT) -> bool {
    wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
}

/// Own the mutex `name`, waiting up to `wait` for its holder to let go.
fn take(name: &str, wait: Duration) -> Option<Held> {
    let wide = wide(name);
    let deadline = Instant::now() + wait;
    loop {
        // SAFETY: `wide` ends in 0 and outlives the call; no security
        // attributes (not inherited by the windows the keeper starts).
        match unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) } {
            Ok(handle) => {
                let left = deadline.saturating_duration_since(Instant::now());
                let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX);
                // SAFETY: `handle` is the mutex just opened.
                if owned(unsafe { WaitForSingleObject(handle, ms) }) {
                    return Some(Held(handle));
                }
                // SAFETY: as above; not owned, so only closed.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            // Windows refuses to open a mutex made by a ds3sm with
            // administrator rights to one without them: that one runs.
            // Ask again until it ends or the time is up.
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            // Any other failure (none is known): ds3sm starts unguarded
            // rather than not at all.
            Err(_) => return Some(Held(HANDLE::default())),
        }
    }
}

/// Bring the running ds3sm's window to the front, restored if it was
/// minimised. Its window is the top-level one titled as ds3sm's of a
/// process with this exe's name; nothing happens when none is found.
fn front_other() {
    let Some(own) = std::env::current_exe().ok().and_then(|p| exe_name(&p)) else {
        return;
    };
    let title = wide(super::TITLE);
    let me = std::process::id();
    let mut after = None;
    // Other programs may have windows of the same title (a folder named
    // ds3sm in Explorer): walk them until one is another ds3sm's.
    for _ in 0..64 {
        // SAFETY: `title` ends in 0 and outlives the call; the other
        // arguments are a window handle Windows gave us or none.
        let Ok(found) =
            (unsafe { FindWindowExW(None, after, PCWSTR::null(), PCWSTR(title.as_ptr())) })
        else {
            return;
        };
        let mut pid = 0u32;
        // SAFETY: `found` is a window handle from the call above; `pid` is
        // a local.
        unsafe { GetWindowThreadProcessId(found, Some(&mut pid)) };
        let other = crate::win::process_path(pid)
            .and_then(|p| exe_name(std::path::Path::new(&p)))
            .is_some_and(|name| name == own);
        if pid != me && other {
            // SAFETY: `found` is a window handle; the calls only restore
            // and activate it.
            unsafe {
                if IsIconic(found).as_bool() {
                    let _ = ShowWindow(found, SW_RESTORE);
                }
                let _ = SetForegroundWindow(found);
            }
            return;
        }
        after = Some(found);
    }
}

/// An executable's file name in lower case, for comparing two of them.
fn exe_name(path: &std::path::Path) -> Option<String> {
    Some(path.file_name()?.to_str()?.to_ascii_lowercase())
}

/// Delete the firewall rules a ds3sm stopped hard may have left, and stop
/// its trace sessions (`etw::stop_leftover_sessions`). Only with
/// administrator rights (without, there is nothing ds3sm could have added,
/// and `netsh` would refuse). The `netsh` calls run side by side, about
/// 0.1 s in all, without a console window.
pub fn sweep() {
    if !crate::win::is_admin() {
        return;
    }
    use std::process::Stdio;
    let running: Vec<_> = LEFTOVER_RULES
        .iter()
        .filter_map(|name| {
            crate::paths::system_command("netsh.exe")
                .args(crate::firewall::delete_all_args(name))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        })
        .collect();
    // Meanwhile: the trace sessions a ds3sm stopped hard left running.
    crate::etw::stop_leftover_sessions();
    for mut netsh in running {
        let _ = netsh.wait();
    }
}

/// After a window that did not close in an orderly way (ended from Task
/// Manager, a panic, a crash): its monitor could not remove its firewall
/// rules or stop its trace sessions and Packet Monitor capture, so the
/// keeper does. None is left for the next monitor's start, which may be
/// long in coming.
pub fn clean_after_crash() {
    if !crate::win::is_admin() {
        return;
    }
    sweep();
    crate::pktcap::stop_leftover();
}

/// The start of the error text `gui::run` gives when eframe could not open
/// the window.
const NO_WINDOW: &str = "the window could not be opened: ";

/// Tell the user, in a plain Windows message box, that ds3sm stopped at its
/// start and why: a window program has no console, and without this the
/// user saw Windows' administrator prompt and then nothing. Called once, by
/// the process whose window failed (never by the keeper for its window).
pub fn tell_failure(error: &str) {
    let text = wide(&failure_text(error));
    let caption = wide("ds3sm");
    // SAFETY: both strings end in 0 and outlive the call; no owner window.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// The message box's text for `error` (the error chain as one line): what
/// happened, the reason in a line (shortened), and where the details are.
fn failure_text(error: &str) -> String {
    const MAX: usize = 300;
    let first = error.lines().next().unwrap_or("").trim();
    let (headline, reason, hint) = match first.strip_prefix(NO_WINDOW) {
        Some(reason) => (
            "ds3sm could not open its window.",
            reason,
            "This can happen over Remote Desktop, in a virtual machine, or when the \
             graphics driver is missing or out of date.\n\n",
        ),
        None => ("ds3sm stopped because of an error.", first, ""),
    };
    let mut short: String = reason.chars().take(MAX).collect();
    if short.len() < reason.len() {
        short.push('…');
    }
    let reason = short;
    format!(
        "{headline}\n\nReason: {reason}\n\n{hint}The details are in crash.log in the ds3sm folder."
    )
}

/// `text` as a 0-terminated UTF-16 string for Windows.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second ds3sm waits for the first, gets nothing while it runs, and
    /// takes over once it has ended, also when it ended without letting go
    /// (stopped hard).
    #[test]
    fn one_ds3sm_holds_the_mutex_and_the_next_takes_over() {
        let name = format!(r"Local\ds3sm-test-{}", std::process::id());
        let first = take(&name, Duration::ZERO).expect("a fresh mutex is free");
        let second = {
            let name = name.clone();
            std::thread::spawn(move || take(&name, Duration::from_millis(50)).is_some())
        };
        assert!(!second.join().unwrap(), "held by the first");
        drop(first);
        let after_orderly = {
            let name = name.clone();
            std::thread::spawn(move || take(&name, Duration::from_secs(1)).is_some())
        };
        assert!(after_orderly.join().unwrap());
        // A holder whose thread ends without releasing: abandoned.
        let crashed = {
            let name = name.clone();
            std::thread::spawn(move || {
                let held = take(&name, Duration::ZERO).expect("free again");
                // Keep the handle but never release, as a process killed
                // while holding it.
                let handle = held.0;
                std::mem::forget(held);
                handle.0 as usize
            })
        };
        let handle = HANDLE(crashed.join().unwrap() as *mut core::ffi::c_void);
        let next = take(&name, Duration::from_secs(1)).expect("abandoned counts as free");
        drop(next);
        // SAFETY: the handle the crashed thread left open.
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    #[test]
    fn a_window_that_could_not_open_is_explained_plainly() {
        let text = failure_text(
            "the window could not be opened: no suitable graphics configuration was found",
        );
        assert!(text.starts_with("ds3sm could not open its window.\n\n"));
        assert!(text.contains("Reason: no suitable graphics configuration was found\n"));
        assert!(text.contains("Remote Desktop"));
        assert!(text.ends_with("The details are in crash.log in the ds3sm folder."));
    }

    #[test]
    fn any_other_start_error_is_named_without_the_window_hint() {
        let text = failure_text("ds3sm could not be started again: access denied\nmore");
        assert!(text.starts_with("ds3sm stopped because of an error.\n\n"));
        assert!(text.contains("Reason: ds3sm could not be started again: access denied\n"));
        assert!(!text.contains("more") && !text.contains("Remote Desktop"));
        // A long reason is shortened.
        let long = failure_text(&"x".repeat(1000));
        assert!(long.contains(&format!("{}…", "x".repeat(300))));
        assert!(!long.contains(&"x".repeat(301)));
    }

    #[test]
    fn programs_are_compared_by_their_exe_name() {
        let a = exe_name(std::path::Path::new(r"C:\Games\ds3sm\DS3SM.exe"));
        let b = exe_name(std::path::Path::new(r"D:\other\ds3sm.exe"));
        assert_eq!(a, b);
        assert_ne!(
            a,
            exe_name(std::path::Path::new(r"C:\Windows\explorer.exe"))
        );
    }

    #[test]
    fn the_sweep_knows_the_rules_ds3sm_makes() {
        assert!(LEFTOVER_RULES.contains(&"ds3sm-leave"));
        assert!(LEFTOVER_RULES.contains(&"ds3sm-block"));
    }

    #[test]
    fn only_a_free_or_abandoned_mutex_is_owned() {
        assert!(owned(WAIT_OBJECT_0));
        assert!(owned(WAIT_ABANDONED));
        assert!(!owned(windows::Win32::Foundation::WAIT_TIMEOUT));
    }
}
