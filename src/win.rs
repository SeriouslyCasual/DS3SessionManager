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
/// every entry of a process that still runs.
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
                if entry.cntThreads > 0 {
                    out.insert(
                        entry.th32ProcessID,
                        String::from_utf16_lossy(&entry.szExeFile[..len]),
                    );
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// The full path of a running process's executable (used for `steam.exe`
/// only: the "leave session" firewall rule names the program, `leave.rs`).
/// Opens the process with the query-limited right, which allows reading its
/// path and nothing else.
pub fn process_path(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    // SAFETY: the handle is checked and closed before returning; `buf` is
    // valid for `len` UTF-16 units and Windows writes the length back.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Whether the process `pid` is still running. A process Windows refuses
/// to open (another user's, a protected one) counts as running: the
/// callers only act on a process that has surely ended. Opens it with the
/// right to wait for it only; an ended process whose handle someone still
/// holds counts as ended (the wait is over), which a process list would
/// still show.
pub fn process_running(pid: u32) -> bool {
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the handle is checked and closed before returning; a wait of
    // no time only asks whether the process has ended.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                running
            }
            Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

/// Whether a UTF-16 executable name (as Windows lists it) is `exe`,
/// ignoring ASCII upper/lower case. Compared unit by unit, with no
/// allocation: `find_process` runs every few seconds over every process.
fn name_matches(name: &[u16], exe: &str) -> bool {
    let lower = |c: u16| {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&c) {
            c + 32
        } else {
            c
        }
    };
    let mut units = name.iter().map(|&n| lower(n));
    let same = exe.encode_utf16().all(|e| units.next() == Some(lower(e)));
    same && units.next().is_none()
}

/// Returns the process ID (PID) of the first running process whose executable
/// name matches `exe` (ignoring upper/lower case), or `None` if none does.
/// A process that has ended but is still listed does not count.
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
                // A process that has ended stays in the list, with no
                // threads, for as long as any program holds a handle to it.
                // It is not running.
                if entry.cntThreads > 0 && name_matches(&entry.szExeFile[..len], exe) {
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

/// The console's QuickEdit mode, switched off for a monitor run and put
/// back when this is dropped (on every exit path).
///
/// With QuickEdit on, a click or a selection in the console window holds
/// every write to it until the selection ends, so the monitor's loop
/// stopped at its next table print: no polls, no enforcement, no logging,
/// for as long as the text stayed selected. Without a console (a front end,
/// output redirected) nothing is changed.
pub struct QuickEditOff(Option<(windows::Win32::Foundation::HANDLE, u32)>);

/// The console input mode with QuickEdit off. `ENABLE_EXTENDED_FLAGS` must
/// be set for Windows to take the QuickEdit bit into account.
fn without_quick_edit(mode: u32) -> u32 {
    use windows::Win32::System::Console::{ENABLE_EXTENDED_FLAGS, ENABLE_QUICK_EDIT_MODE};
    (mode | ENABLE_EXTENDED_FLAGS.0) & !ENABLE_QUICK_EDIT_MODE.0
}

/// The mode to put back: the one found, with the flag that makes Windows
/// read its QuickEdit bit again.
fn restored_mode(prev: u32) -> u32 {
    prev | windows::Win32::System::Console::ENABLE_EXTENDED_FLAGS.0
}

/// Switch QuickEdit off on the console input, if there is one and it is on.
/// Failures are ignored (no console: nothing to do).
pub fn quick_edit_off() -> QuickEditOff {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    // SAFETY: standard handle query plus get/set of its mode with a valid
    // out-pointer; no memory is shared with the OS beyond the call.
    unsafe {
        let Ok(h) = GetStdHandle(STD_INPUT_HANDLE) else {
            return QuickEditOff(None);
        };
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(h, &mut mode).is_err() {
            return QuickEditOff(None);
        }
        let off = without_quick_edit(mode.0);
        if off == mode.0 || SetConsoleMode(h, CONSOLE_MODE(off)).is_err() {
            return QuickEditOff(None);
        }
        QuickEditOff(Some((h, mode.0)))
    }
}

impl Drop for QuickEditOff {
    fn drop(&mut self) {
        use windows::Win32::System::Console::{CONSOLE_MODE, SetConsoleMode};
        if let Some((h, prev)) = self.0.take() {
            // SAFETY: the standard input handle read at start (owned by the
            // process, never closed by ds3sm) and a plain mode value.
            unsafe {
                let _ = SetConsoleMode(h, CONSOLE_MODE(restored_mode(prev)));
            }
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

/// The stop flag the close handler sets: the current run's (a front end can
/// run the monitor more than once in one process).
static CLOSE_STOP: std::sync::Mutex<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
    std::sync::Mutex::new(None);
/// Whether the handler is installed (once per process).
static CLOSE_HANDLER: std::sync::Once = std::sync::Once::new();
/// Set once the current run has cleaned up; the close handler then
/// returns. Cleared when a run installs its stop flag.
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
    if let Some(stop) = CLOSE_STOP
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    wait_for(&CLEANUP_DONE, CLOSE_GRACE);
    windows::core::BOOL(1)
}

/// Make `stop` the flag a console close sets, for a new run: the cleanup
/// of the run before no longer counts.
fn arm_close(stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    CLEANUP_DONE.store(false, std::sync::atomic::Ordering::SeqCst);
    *CLOSE_STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop);
}

/// On console close, logoff or shutdown, set `stop` at once (no second
/// press) and keep the process alive until [`cleanup_done`] or the grace
/// period. Install it after the Ctrl+C handler: Windows asks the most
/// recently installed handler first. Called at the start of each run: the
/// handler is installed once per process, the flag is this run's.
pub fn stop_on_console_close(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    arm_close(stop);
    let mut installed = Ok(());
    CLOSE_HANDLER.call_once(|| {
        // SAFETY: `close_handler` is a plain function with the signature
        // Windows expects, and only touches statics that live for the
        // whole program.
        installed = unsafe { SetConsoleCtrlHandler(Some(close_handler), true) };
    });
    installed?;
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

/// The Steam client's own link to an account's profile page.
pub fn steam_profile_url(steam_id: u64) -> String {
    format!("steam://url/SteamIDPage/{steam_id}")
}

/// Open an account's profile in the Steam client (the user's own click
/// from there on; nothing is sent anywhere by ds3sm).
pub fn open_steam_profile(steam_id: u64) -> anyhow::Result<()> {
    open_steam_url(&steam_profile_url(steam_id), "the Steam profile")
}

/// Steam's own page of the accounts this account blocked, opened in the
/// Steam client. Not tested yet: whether the Steam client opens this
/// community page through `openurl` is unverified.
pub const STEAM_BLOCKED_PAGE: &str =
    "steam://openurl/https://steamcommunity.com/my/friends/blocked";

/// Open [`STEAM_BLOCKED_PAGE`] in the Steam client.
pub fn open_steam_blocked_page() -> anyhow::Result<()> {
    open_steam_url(STEAM_BLOCKED_PAGE, "Steam's blocked-players page")
}

/// MaxMind's page about GeoLite2, where the free City database is
/// downloaded with the user's own account.
#[cfg(feature = "gui")]
pub const GEOLITE_PAGE: &str = "https://dev.maxmind.com/geoip/geolite2-free-geolocation-data";

/// Open [`GEOLITE_PAGE`] in the user's browser (their own click; ds3sm
/// itself makes no web request).
#[cfg(feature = "gui")]
pub fn open_geolite_page() -> anyhow::Result<()> {
    open_steam_url(GEOLITE_PAGE, "MaxMind's page")
}

/// The display settings guide in the public repository
/// (`guides/display-settings.md`), as GitHub shows it.
#[cfg(feature = "gui")]
pub const DISPLAY_GUIDE: &str =
    "https://github.com/SeriouslyCasual/DS3SessionManager/blob/main/guides/display-settings.md";

/// Open [`DISPLAY_GUIDE`] in the user's browser (their own click; ds3sm
/// itself makes no web request).
#[cfg(feature = "gui")]
pub fn open_display_guide() -> anyhow::Result<()> {
    open_steam_url(DISPLAY_GUIDE, "the display settings guide")
}

/// Show a folder in File Explorer.
#[cfg(feature = "gui")]
pub fn open_folder(folder: &std::path::Path) -> anyhow::Result<()> {
    anyhow::ensure!(folder.is_dir(), "{} is not a folder", folder.display());
    // Explorer lives in the Windows folder itself, one above System32.
    let system32 = crate::paths::system_tool("explorer.exe");
    let explorer = system32
        .parent()
        .and_then(std::path::Path::parent)
        .map(|windows| windows.join("explorer.exe"))
        .unwrap_or(system32);
    // Explorer's exit code says nothing (it hands the folder to the running
    // shell and leaves), so only starting it is checked.
    std::process::Command::new(explorer).arg(folder).spawn()?;
    Ok(())
}

/// Hand a link to Windows, which passes it to the program registered for
/// it (the Steam client for `steam://`).
// Asked of Windows directly (`ShellExecuteW`, what `rundll32
// url.dll,FileProtocolHandler` ends in): no helper process is started.
fn open_steam_url(url: &str, what: &str) -> anyhow::Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
    let (verb, link) = (wide("open"), wide(url));
    // SAFETY: both strings end in 0 and outlive the call; no parameters,
    // no folder.
    let started = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(link.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // By Windows' own rule a value above 32 means it worked.
    anyhow::ensure!(started.0 as usize > 32, "could not open {what}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_profile_url_names_only_the_id() {
        assert_eq!(
            steam_profile_url(76561190000000001),
            "steam://url/SteamIDPage/76561190000000001"
        );
    }

    #[test]
    fn process_names_match_without_ascii_case() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(name_matches(&w("DarkSoulsIII.exe"), DS3_EXE));
        assert!(name_matches(&w("darksoulsiii.EXE"), DS3_EXE));
        assert!(!name_matches(&w("DarkSoulsIII.exe2"), DS3_EXE));
        assert!(!name_matches(&w("DarkSoulsIII.ex"), DS3_EXE));
        assert!(!name_matches(&w(""), DS3_EXE));
        // Other letters must match exactly (an accented E and e here).
        assert!(name_matches(&w("\u{c9}t.exe"), "\u{c9}T.EXE"));
        assert!(!name_matches(&w("\u{e9}t.exe"), "\u{c9}t.exe"));
    }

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

    /// QuickEdit goes off with the flag that makes Windows read it; the
    /// mode put back keeps everything the console had.
    #[test]
    fn quick_edit_is_switched_off_and_back() {
        use windows::Win32::System::Console::{
            ENABLE_EXTENDED_FLAGS, ENABLE_INSERT_MODE, ENABLE_QUICK_EDIT_MODE,
        };
        let (qe, ext, ins) = (
            ENABLE_QUICK_EDIT_MODE.0,
            ENABLE_EXTENDED_FLAGS.0,
            ENABLE_INSERT_MODE.0,
        );
        let off = without_quick_edit(qe | ext | ins);
        assert_eq!(off, ext | ins);
        assert_eq!(without_quick_edit(qe), ext, "the flag is added");
        assert_eq!(restored_mode(qe | ins), qe | ext | ins);
    }

    /// A second run in one process: the close handler is installed once,
    /// stops the newest run's flag, and waits for that run's cleanup only.
    #[test]
    fn each_run_gets_its_own_close_flags() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let first = Arc::new(AtomicBool::new(false));
        stop_on_console_close(Arc::clone(&first)).unwrap();
        cleanup_done();
        let second = Arc::new(AtomicBool::new(false));
        stop_on_console_close(Arc::clone(&second)).unwrap();
        assert!(
            !CLEANUP_DONE.load(Ordering::SeqCst),
            "reset for the new run"
        );
        let held = CLOSE_STOP.lock().unwrap().clone().unwrap();
        assert!(Arc::ptr_eq(&held, &second));
        cleanup_done();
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
