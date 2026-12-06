//! Small Windows helpers: finding the game process and checking for admin.
//!
//! These call the Windows API through Microsoft's official `windows` crate,
//! which provides Rust declarations for nearly every Win32 function. Calling
//! into the OS is `unsafe` because the compiler can't check what the OS does
//! with the program's pointers. So every `unsafe` block carries a `// SAFETY:` comment
//! explaining why the call is correct.
//!
//! Note: listing processes only reads a system snapshot. The program never opens a
//! handle to the game process here.

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::Shell::IsUserAnAdmin;

/// The game's executable name.
pub const DS3_EXE: &str = "DarkSoulsIII.exe";

/// The Steam client's executable name. DS3's peer-to-peer packets are sent
/// and received by this process, not by the game (confirmed with `probe`).
pub const STEAM_EXE: &str = "steam.exe";

/// Executable name for each running PID (used by `probe`'s per-process
/// traffic breakdown). Same snapshot walk as [`find_process`], but collects
/// every entry.
pub fn process_names() -> std::collections::HashMap<u32, String> {
    let mut out = std::collections::HashMap::new();
    // SAFETY: as in `find_process`.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                out.insert(
                    entry.th32ProcessID,
                    String::from_utf16_lossy(&entry.szExeFile[..len]),
                );
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Returns the process ID (PID) of the first running process whose executable
/// name matches `exe` (ignoring upper/lower case), or `None` if none does.
pub fn find_process(exe: &str) -> Option<u32> {
    // SAFETY: Toolhelp snapshot APIs with a correctly sized entry struct; the
    // snapshot handle is closed before returning.
    unsafe {
        // Step 1: ask Windows for a snapshot of all running processes.
        // `.ok()?` turns a failure into `None` and returns early.
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;

        // Step 2: prepare the struct Windows fills in for each process.
        // Win32 requires `dwSize` to be set to the struct's size before the
        // first call (it's how Windows versions the struct). `..Default::default()`
        // fills every other field with zeros.
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        // Step 3: walk the list: First, then Next until it reports the end.
        let mut found = None;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                // `szExeFile` is a fixed-size UTF-16 buffer ending in a 0.
                // Find that 0 to get the real length (or use the whole buffer
                // if there isn't one).
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                // Windows strings are UTF-16; convert to a Rust `String`.
                // "lossy" replaces any invalid characters instead of failing.
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(exe) {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break; // no more processes
                }
            }
        }

        // Step 4: always release the snapshot handle. `let _ =` ignores the
        // result on purpose; there's nothing useful to do if closing fails.
        let _ = CloseHandle(snap);
        found
    }
}

/// Turn on ANSI escape-code handling in the Windows console.
///
/// The live table redraws itself with `ESC[2J ESC[H` ("clear screen, cursor
/// home"). Windows Terminal understands that out of the box, but the classic
/// console host behind cmd.exe and PowerShell only does once a program
/// enables "virtual terminal processing" on its output handle. Without this,
/// the codes print literally (`←[2J←[H`) and each refresh is appended below
/// the last instead of replacing it. Failure is ignored: if output is
/// redirected to a file there is no console mode to set.
pub fn enable_ansi() {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    // SAFETY: standard handle query plus get/set of its mode with a valid
    // out-pointer; no memory is shared with the OS beyond the call.
    unsafe {
        let Ok(h) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return;
        };
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(h, &mut mode).is_ok() {
            let _ = SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
}

/// True if this program is running with administrator rights (needed for
/// kernel event tracing).
pub fn is_admin() -> bool {
    // SAFETY: no arguments; returns a BOOL.
    unsafe { IsUserAnAdmin().as_bool() }
}

/// This process's own resource use (E8): CPU time so far and memory now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SelfUsage {
    pub user_ms: f64,
    pub kernel_ms: f64,
    /// Physical memory in use (working set), bytes.
    pub working_set: u64,
    /// Memory committed to this process alone (private bytes), bytes.
    pub private: u64,
}

/// A FILETIME duration (100 ns units) in milliseconds.
fn filetime_ms(f: windows::Win32::Foundation::FILETIME) -> f64 {
    ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) as f64 / 10_000.0
}

/// CPU time and memory of this process. Only reads counters about ds3sm
/// itself; no other process is opened.
pub fn self_usage() -> Option<SelfUsage> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    let mut m = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
    // closing; the out-pointers point to live locals of the right types, and
    // `cb` gives the size of the (extended) counters struct.
    unsafe {
        let h = GetCurrentProcess();
        GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).ok()?;
        GetProcessMemoryInfo(h, (&raw mut m).cast(), m.cb).ok()?;
    }
    Some(SelfUsage {
        user_ms: filetime_ms(u),
        kernel_ms: filetime_ms(k),
        working_set: m.WorkingSetSize as u64,
        private: m.PrivateUsage as u64,
    })
}

/// Whole-system CPU time so far, in ms: (idle, kernel including idle, user),
/// summed over all cores. Packet Monitor and the kernel trace run inside
/// Windows, so their cost shows here rather than in [`self_usage`].
pub fn system_times() -> Option<(f64, f64, f64)> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    let (mut i, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the three out-pointers point to live FILETIME locals.
    unsafe { GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)).ok()? };
    Some((filetime_ms(i), filetime_ms(k), filetime_ms(u)))
}

// ---------------------------------------------------------------------------
// Console close
// ---------------------------------------------------------------------------
// Closing the console window (the X button) sends CTRL_CLOSE_EVENT, and
// Windows ends the process as soon as the handler returns, or after about
// 5 s. The `ctrlc` crate's handler returns at once, so a run closed that way
// never reached its cleanup (firewall rules stayed). This handler stops the
// monitor and holds the process until the cleanup is done or the grace
// period runs out. Logoff and shutdown events go the same way, though
// Windows only sends them to console programs that load no window library.

/// The stop flag the close handler sets (the monitor's own).
static CLOSE_STOP: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::OnceLock::new();
/// Set once the monitor has cleaned up; the close handler then returns.
static CLEANUP_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// How long the close handler waits for the cleanup, under Windows' ~5 s.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_millis(4_500);

/// Console events that end the process (close, logoff, shutdown), as
/// opposed to Ctrl+C and Ctrl+Break, which the monitor's own handler takes.
fn ends_process(ctrl: u32) -> bool {
    use windows::Win32::System::Console::{
        CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };
    matches!(
        ctrl,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    )
}

/// Wait until `done` is set or `grace` has passed; true if it was set.
fn wait_for(done: &std::sync::atomic::AtomicBool, grace: std::time::Duration) -> bool {
    use std::sync::atomic::Ordering;
    let deadline = std::time::Instant::now() + grace;
    while !done.load(Ordering::SeqCst) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    true
}

unsafe extern "system" fn close_handler(ctrl: u32) -> windows::core::BOOL {
    if !ends_process(ctrl) {
        // Not a closing event: the next handler (Ctrl+C's) gets it.
        return windows::core::BOOL(0);
    }
    if let Some(stop) = CLOSE_STOP.get() {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    wait_for(&CLEANUP_DONE, CLOSE_GRACE);
    windows::core::BOOL(1)
}

/// On console close, logoff or shutdown, set `stop` at once (no second
/// press) and keep the process alive until [`cleanup_done`] or the grace
/// period. Install it after the Ctrl+C handler: Windows asks the most
/// recently installed handler first.
pub fn stop_on_console_close(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    let _ = CLOSE_STOP.set(stop);
    // SAFETY: `close_handler` is a plain function with the signature Windows
    // expects, and only touches statics that live for the whole program.
    unsafe { SetConsoleCtrlHandler(Some(close_handler), true)? };
    Ok(())
}

/// The monitor's cleanup is finished: a waiting close handler may return
/// (and Windows then ends the process).
pub fn cleanup_done() {
    CLEANUP_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Calls [`cleanup_done`] when dropped. Created before anything that needs
/// cleaning up, it is dropped after all of it, on every exit path.
pub struct CleanupGuard;

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        cleanup_done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_closing_events_end_the_process() {
        use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
        assert!(ends_process(2) && ends_process(5) && ends_process(6));
        assert!(!ends_process(CTRL_C_EVENT) && !ends_process(CTRL_BREAK_EVENT));
    }

    #[test]
    fn close_wait_returns_when_cleanup_is_done_or_the_grace_ends() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        let done = AtomicBool::new(false);
        let t = Instant::now();
        assert!(!wait_for(&done, Duration::from_millis(60)));
        assert!(t.elapsed() >= Duration::from_millis(60));
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let d = std::sync::Arc::clone(&done);
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            d.store(true, Ordering::SeqCst);
        });
        assert!(wait_for(&done, Duration::from_secs(5)));
        h.join().unwrap();
    }

    #[test]
    fn self_usage_reads_this_process() {
        let a = self_usage().expect("own counters");
        // Burn a little CPU, then the user time must not go backwards.
        let mut x = 0u64;
        for i in 0..2_000_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        let b = self_usage().unwrap();
        assert!(b.user_ms + b.kernel_ms >= a.user_ms + a.kernel_ms);
        assert!(b.working_set > 0 && b.private > 0);
        let (idle, kernel, user) = system_times().expect("system counters");
        assert!(kernel >= idle && user >= 0.0);
    }
}
