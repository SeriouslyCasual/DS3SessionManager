//! Borderless window for Dark Souls III, from outside the game (no memory
//! access, no injection): `ds3sm borderless on|off|status`, and
//! `ds3sm monitor --borderless`, which keeps it applied.
//!
//! # Why
//!
//! Exclusive fullscreen runs the monitor at the game's mode (60 Hz). A
//! borderless window keeps the desktop's refresh rate (e.g. 240 Hz), so each
//! of the game's 60 frames reaches the screen at the next refresh instead of
//! waiting for a 60 Hz scanout; it also lets an overlay sit on top later.
//!
//! # Lowest latency: independent flip
//!
//! A composed window (DWM copies the game's frame into the desktop) adds
//! latency. A window that exactly covers its monitor, with the game's frames
//! the monitor's size, can get *independent flip*: the frames go straight
//! to the display hardware with the efficiency of exclusive fullscreen
//! (Microsoft, "For best performance, use DXGI flip model"). DS3 is a DX11
//! game with the old blt present model, so it needs Windows 11's
//! "Optimizations for windowed games", which upgrades such games to the
//! flip model. `on` turns that on for DS3 alone (a per-app value under
//! `HKCU\Software\Microsoft\DirectX\UserGpuPreferences`, the same place the
//! Settings app writes; effective at the next game start) unless
//! `--no-optimize`. Conditions ds3sm checks: the window covers the game's
//! own monitor exactly, and the game's resolution equals the monitor's
//! (otherwise scaling may force composition). Verify with PresentMon:
//! `PresentMode` should read `Hardware: Independent Flip`.
//!
//! # How (compared with DS3ConnectionInfo)
//!
//! DS3ConnectionInfo overwrites the style with `WS_POPUP`, sizes the window
//! to the primary monitor, restores a fixed style and never reapplies.
//! ds3sm instead removes only the frame bits, covers the monitor the game is
//! on (per-monitor DPI aware, physical pixels), saves the original style and
//! rectangle for `off`, and the monitor reapplies it if the game resets it.

use anyhow::{Context, Result, bail};
use std::path::Path;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetClientRect, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HWND_TOP, IsWindowVisible,
    SWP_FRAMECHANGED, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos,
};
use windows::core::{BOOL, PCWSTR};

// Window style bits (winuser.h).
const WS_POPUP: u32 = 0x8000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_CAPTION: u32 = 0x00C0_0000; // WS_BORDER | WS_DLGFRAME
const WS_THICKFRAME: u32 = 0x0004_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_MINIMIZEBOX: u32 = 0x0002_0000;
const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
/// The frame: everything that draws a border or title bar.
const FRAME: u32 = WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
// Extended styles that draw edges.
const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
const WS_EX_WINDOWEDGE: u32 = 0x0000_0100;
const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
const WS_EX_STATICEDGE: u32 = 0x0002_0000;
const EX_EDGES: u32 = WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_STATICEDGE;
/// DS3's own windowed style (WS_VISIBLE | WS_CLIPSIBLINGS | WS_CAPTION |
/// WS_SYSMENU | WS_MINIMIZEBOX), used by `off` when no saved style matches.
const DS3_WINDOWED_STYLE: u32 = 0x14CA_0000;

/// The game window's class and title.
const DS3_WINDOW: &str = "DARK SOULS III";
/// Saved original style and rectangle, for `off` from a later process.
const STATE_FILE: &str = "runs/borderless_state.txt";
/// Per-app DirectX preferences (the Settings app's Graphics page).
const GPU_PREFS_KEY: &str = r"HKCU\Software\Microsoft\DirectX\UserGpuPreferences";
const SWAP_UPGRADE: &str = "SwapEffectUpgradeEnable";

/// The borderless style for an original style: frame bits off, popup on.
pub fn borderless_style(style: u32) -> u32 {
    (style & !FRAME) | WS_POPUP | WS_VISIBLE
}

/// The borderless extended style: edge bits off.
pub fn borderless_ex_style(ex: u32) -> u32 {
    ex & !EX_EDGES
}

/// Whether a style is already borderless.
pub fn is_borderless(style: u32) -> bool {
    style & FRAME == 0 && style & WS_POPUP != 0
}

/// Set `key=value;` in a DirectX preference string (`A=1;B=2;`), keeping
/// every other entry.
pub fn pref_set(data: &str, key: &str, value: &str) -> String {
    let mut out: Vec<String> = data
        .split(';')
        .filter(|e| !e.is_empty() && e.split('=').next() != Some(key))
        .map(str::to_string)
        .collect();
    out.push(format!("{key}={value}"));
    format!("{};", out.join(";"))
}

/// Remove `key` from a DirectX preference string.
pub fn pref_remove(data: &str, key: &str) -> String {
    let out: Vec<&str> = data
        .split(';')
        .filter(|e| !e.is_empty() && e.split('=').next() != Some(key))
        .collect();
    if out.is_empty() {
        String::new()
    } else {
        format!("{};", out.join(";"))
    }
}

/// The value of `key` in a DirectX preference string.
pub fn pref_get<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    data.split(';')
        .filter_map(|e| e.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

/// The saved state: pid, style, ex style, window rect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub pid: u32,
    pub style: u32,
    pub ex_style: u32,
    pub rect: (i32, i32, i32, i32),
}

impl Saved {
    pub fn to_line(&self) -> String {
        let (l, t, r, b) = self.rect;
        format!(
            "{} {:#x} {:#x} {l} {t} {r} {b}",
            self.pid, self.style, self.ex_style
        )
    }

    pub fn parse(line: &str) -> Option<Self> {
        let v: Vec<&str> = line.split_whitespace().collect();
        let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let int = |s: &str| s.parse::<i32>().ok();
        if v.len() != 7 {
            return None;
        }
        Some(Self {
            pid: v[0].parse().ok()?,
            style: hex(v[1])?,
            ex_style: hex(v[2])?,
            rect: (int(v[3])?, int(v[4])?, int(v[5])?, int(v[6])?),
        })
    }
}

// ---------------------------------------------------------------------------
// Windows side
// ---------------------------------------------------------------------------

/// Work in physical pixels on every monitor (call once, before any window
/// geometry). Failure (already set) is harmless.
pub fn dpi_aware() {
    // SAFETY: process-wide setting with a constant argument.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

struct Find {
    pid: u32,
    found: Option<HWND>,
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: `lp` is the `&mut Find` passed to EnumWindows below, alive for
    // the whole enumeration.
    let f = unsafe { &mut *(lp.0 as *mut Find) };
    let mut pid = 0u32;
    // SAFETY: valid window handle from the enumeration, valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != f.pid {
        return BOOL(1);
    }
    let mut buf = [0u16; 64];
    // SAFETY: valid handle and buffer.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    let mut tbuf = [0u16; 64];
    // SAFETY: valid handle and buffer.
    let n = unsafe { GetWindowTextW(hwnd, &mut tbuf) };
    let title = String::from_utf16_lossy(&tbuf[..n.max(0) as usize]);
    // SAFETY: valid handle.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    // The title is "DARK SOULS III"; the class may differ between versions.
    if visible && (title == DS3_WINDOW || class == DS3_WINDOW) {
        f.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// The game's main window.
pub fn find_window(pid: u32) -> Option<HWND> {
    let mut f = Find { pid, found: None };
    // SAFETY: the callback only dereferences `f`, which outlives the call.
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut f as *mut Find as isize));
    }
    f.found
}

/// The game's monitor: its full rectangle, device name and refresh rate.
pub struct MonitorInfo {
    pub rect: RECT,
    pub hz: u32,
    pub width: u32,
    pub height: u32,
}

pub fn monitor_of(hwnd: HWND) -> Option<MonitorInfo> {
    // SAFETY: valid window handle; MONITORINFOEXW starts with MONITORINFO
    // and cbSize tells Windows which struct it got.
    unsafe {
        let hm = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(hm, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            return None;
        }
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let hz =
            if EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
                .as_bool()
            {
                dm.dmDisplayFrequency
            } else {
                0
            };
        let r = mi.monitorInfo.rcMonitor;
        Some(MonitorInfo {
            rect: r,
            hz,
            width: (r.right - r.left) as u32,
            height: (r.bottom - r.top) as u32,
        })
    }
}

fn styles(hwnd: HWND) -> (u32, u32) {
    // SAFETY: valid window handle; reads only.
    unsafe {
        (
            GetWindowLongPtrW(hwnd, GWL_STYLE) as u32,
            GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32,
        )
    }
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: valid handle and out-pointer.
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    // SAFETY: valid handle and out-pointer.
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (r.right - r.left, r.bottom - r.top)
}

fn set_window(hwnd: HWND, style: u32, ex: u32, r: RECT) -> Result<()> {
    // SAFETY: valid window handle owned by another process; changing its
    // style and position is ordinary window management (as the Settings
    // app or a window manager does), no memory access.
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, style as i32 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as i32 as isize);
        SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        )
        .context("SetWindowPos")?;
    }
    Ok(())
}

/// Whether the window currently covers its monitor without a frame.
pub fn applied(hwnd: HWND) -> bool {
    let (style, _) = styles(hwnd);
    let Some(m) = monitor_of(hwnd) else {
        return false;
    };
    is_borderless(style) && window_rect(hwnd) == m.rect
}

/// Make the window borderless on its own monitor. Saves the original state
/// first (unless already borderless). Returns the client size the game had
/// before, for the resolution check.
pub fn apply(pid: u32, hwnd: HWND) -> Result<(i32, i32)> {
    let (style, ex) = styles(hwnd);
    let before = client_size(hwnd);
    if !is_borderless(style) {
        let r = window_rect(hwnd);
        let saved = Saved {
            pid,
            style,
            ex_style: ex,
            rect: (r.left, r.top, r.right, r.bottom),
        };
        let _ = std::fs::create_dir_all("runs");
        std::fs::write(STATE_FILE, saved.to_line() + "\n")
            .with_context(|| format!("saving {STATE_FILE}"))?;
    }
    let m = monitor_of(hwnd).context("finding the game's monitor")?;
    set_window(
        hwnd,
        borderless_style(style),
        borderless_ex_style(ex),
        m.rect,
    )?;
    Ok(before)
}

/// Restore the saved style and rectangle (or DS3's windowed style, centred
/// on its monitor at the current size, if the saved state is from another
/// game process).
pub fn restore(pid: u32, hwnd: HWND) -> Result<()> {
    let saved = std::fs::read_to_string(STATE_FILE)
        .ok()
        .and_then(|s| Saved::parse(s.trim()))
        .filter(|s| s.pid == pid);
    let (style, ex) = styles(hwnd);
    match saved {
        Some(s) => {
            let (l, t, r, b) = s.rect;
            set_window(
                hwnd,
                s.style,
                s.ex_style,
                RECT {
                    left: l,
                    top: t,
                    right: r,
                    bottom: b,
                },
            )?;
        }
        None => {
            let m = monitor_of(hwnd).context("finding the game's monitor")?;
            // Keep the client size the game renders at; add a title bar.
            let (w, h) = client_size(hwnd);
            let (w, h) = (w.min(m.width as i32), h.min(m.height as i32 - 40));
            let left = m.rect.left + (m.width as i32 - w) / 2;
            // Leave room for the title bar at the top of the monitor.
            let top = (m.rect.top + (m.height as i32 - h) / 2).max(m.rect.top + 30);
            set_window(
                hwnd,
                (style & !WS_POPUP) | DS3_WINDOWED_STYLE,
                ex | WS_EX_WINDOWEDGE,
                RECT {
                    left,
                    top,
                    right: left + w,
                    bottom: top + h,
                },
            )?;
        }
    }
    let _ = std::fs::remove_file(STATE_FILE);
    Ok(())
}

// ---------------------------------------------------------------------------
// Registry (reg.exe, so every change is the same command a user could run)
// ---------------------------------------------------------------------------

fn reg_query(key: &str, value: &str) -> Option<String> {
    let out = std::process::Command::new("reg")
        .args(["query", key, "/v", value])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(|l| {
        let l = l.trim_start();
        let rest = l.strip_prefix(value)?.trim_start();
        let rest = rest.split_once(char::is_whitespace)?.1.trim_start();
        Some(rest.trim_end().to_string())
    })
}

fn reg_set(key: &str, value: &str, data: &str) -> Result<()> {
    let st = std::process::Command::new("reg")
        .args(["add", key, "/v", value, "/t", "REG_SZ", "/d", data, "/f"])
        .output()
        .context("running reg add")?;
    if !st.status.success() {
        bail!("reg add failed: {}", String::from_utf8_lossy(&st.stderr));
    }
    Ok(())
}

fn reg_delete(key: &str, value: &str) -> Result<()> {
    let _ = std::process::Command::new("reg")
        .args(["delete", key, "/v", value, "/f"])
        .output()
        .context("running reg delete")?;
    Ok(())
}

/// The game's full executable path (the per-app preference's value name).
pub fn exe_path(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    // SAFETY: query-only handle, sized buffer, handle closed before return.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(h);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Windows' "Optimizations for windowed games" for DS3: per-app value, and
/// the global switch.
pub struct Optimization {
    pub per_app: Option<bool>,
    pub global: Option<bool>,
}

pub fn optimization(exe: &str) -> Optimization {
    let on = |d: Option<String>| d.and_then(|d| pref_get(&d, SWAP_UPGRADE).map(|v| v == "1"));
    Optimization {
        per_app: on(reg_query(GPU_PREFS_KEY, exe)),
        global: on(reg_query(GPU_PREFS_KEY, "DirectXUserGlobalSettings")),
    }
}

/// Turn the windowed-game optimization on or off for DS3 only, keeping any
/// other per-app preference (e.g. the GPU choice).
pub fn set_optimization(exe: &str, on: bool) -> Result<()> {
    let cur = reg_query(GPU_PREFS_KEY, exe).unwrap_or_default();
    let new = if on {
        pref_set(&cur, SWAP_UPGRADE, "1")
    } else {
        pref_remove(&cur, SWAP_UPGRADE)
    };
    if new.is_empty() {
        reg_delete(GPU_PREFS_KEY, exe)
    } else {
        reg_set(GPU_PREFS_KEY, exe, &new)
    }
}

/// Hardware-accelerated GPU scheduling (system-wide; reported only).
fn hags() -> Option<bool> {
    reg_query(
        r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
        "HwSchMode",
    )
    .map(|v| v.trim() == "0x2")
}

/// Game Mode (on unless turned off; reported only).
fn game_mode() -> bool {
    reg_query(r"HKCU\Software\Microsoft\GameBar", "AutoGameModeEnabled")
        .is_none_or(|v| v.trim() != "0x0")
}

// ---------------------------------------------------------------------------
// `ds3sm borderless`
// ---------------------------------------------------------------------------

#[derive(clap::Args, Clone, Debug)]
pub struct BorderlessArgs {
    #[command(subcommand)]
    pub cmd: BorderlessCmd,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum BorderlessCmd {
    /// Make DS3 borderless on its monitor (set DS3 to windowed mode at your
    /// monitor's resolution first) and turn on Windows' optimization for
    /// windowed games for DS3.
    On {
        /// Leave Windows' "Optimizations for windowed games" setting alone.
        #[arg(long)]
        no_optimize: bool,
    },
    /// Restore the window frame; also remove DS3's per-app optimization
    /// value if `--optimize-off`.
    Off {
        /// Also remove DS3's value for Windows' optimization for windowed
        /// games (other per-app settings for DS3 are kept).
        #[arg(long)]
        optimize_off: bool,
    },
    /// Show the window, monitor and Windows settings that affect latency.
    Status,
}

fn game() -> Result<(u32, HWND)> {
    let pid =
        crate::win::find_process(crate::win::DS3_EXE).context("Dark Souls III isn't running")?;
    let hwnd = find_window(pid).context("the game window isn't open yet")?;
    Ok((pid, hwnd))
}

/// Most a framed window's title bar can take off the client height (a
/// 4K-wide framed window is squeezed to fit the screen, e.g. 3840x2130 on a
/// 2160-pixel monitor, while the game itself is set to the full size).
const TITLE_BAR_MAX: i32 = 100;

/// Warning when the game's resolution (read from its window's client size)
/// doesn't match the monitor, which may stop independent flip. A client
/// that is full width and short only by a title bar's height is the
/// framed window being squeezed, not a smaller resolution.
pub fn resolution_note(game_wh: (i32, i32), m: &MonitorInfo) -> Option<String> {
    let (w, h) = game_wh;
    let (mw, mh) = (m.width as i32, m.height as i32);
    let squeezed = w == mw && (0..=TITLE_BAR_MAX).contains(&(mh - h));
    (!squeezed && (w != mw || h != mh)).then(|| {
        format!(
            "the game renders at {w}x{h} on a {}x{} monitor, so its frames are scaled. The display \
             hardware can often scale within 0.25x-4x and keep independent flip, but Windows may \
             compose instead; check with PresentMon, or set DS3's resolution to {}x{} (windowed) \
             to rule it out",
            m.width, m.height, m.width, m.height
        )
    })
}

pub fn run(a: BorderlessArgs) -> Result<()> {
    dpi_aware();
    let (pid, hwnd) = game()?;
    let exe = exe_path(pid);
    match a.cmd {
        BorderlessCmd::On { no_optimize } => {
            let before = apply(pid, hwnd)?;
            let m = monitor_of(hwnd).context("finding the game's monitor")?;
            println!("borderless on: {}x{} at {} Hz", m.width, m.height, m.hz);
            if let Some(n) = resolution_note(before, &m) {
                println!("warning: {n}");
            }
            if !no_optimize {
                match &exe {
                    Some(e) => {
                        if optimization(e).per_app == Some(true) {
                            println!(
                                "Windows' optimization for windowed games: already on for DS3"
                            );
                        } else {
                            set_optimization(e, true)?;
                            if optimization(e).per_app == Some(true) {
                                println!(
                                    "Windows' optimization for windowed games turned on for DS3 \
                                     (takes effect the next time the game starts)"
                                );
                            } else {
                                println!(
                                    "warning: wrote the optimization value for DS3 but couldn't \
                                     read it back; check with `ds3sm borderless status`"
                                );
                            }
                        }
                    }
                    None => println!("note: couldn't read the game's path; optimization not set"),
                }
            }
        }
        BorderlessCmd::Off { optimize_off } => {
            restore(pid, hwnd)?;
            println!("borderless off");
            if optimize_off && let Some(e) = &exe {
                set_optimization(e, false)?;
                println!("DS3's per-app optimization value removed");
            }
        }
        BorderlessCmd::Status => status(pid, hwnd, exe.as_deref()),
    }
    Ok(())
}

fn status(pid: u32, hwnd: HWND, exe: Option<&str>) {
    let (style, ex) = styles(hwnd);
    let (cw, ch) = client_size(hwnd);
    println!("DS3 pid {pid}, window style {style:#x} ex {ex:#x}, client {cw}x{ch}");
    println!(
        "borderless: {}",
        if applied(hwnd) {
            "yes, covering its monitor"
        } else if is_borderless(style) {
            "no frame, but not covering the monitor exactly"
        } else {
            "no"
        }
    );
    if let Some(m) = monitor_of(hwnd) {
        println!("monitor: {}x{} at {} Hz", m.width, m.height, m.hz);
        if let Some(n) = resolution_note((cw, ch), &m) {
            println!("warning: {n}");
        }
    }
    let saved = Path::new(STATE_FILE).exists();
    println!(
        "saved original window: {}",
        if saved { "yes" } else { "no" }
    );
    if let Some(e) = exe {
        let o = optimization(e);
        let text = |v: Option<bool>| match v {
            Some(true) => "on",
            Some(false) => "off",
            None => "not set",
        };
        println!(
            "optimizations for windowed games: DS3 {}, global {}",
            text(o.per_app),
            text(o.global)
        );
    }
    println!(
        "hardware-accelerated GPU scheduling: {}",
        match hags() {
            Some(true) => "on",
            Some(false) => "off",
            None =>
                "not set (Windows default for your GPU; Settings > System > Display > Graphics)",
        }
    );
    println!("game mode: {}", if game_mode() { "on" } else { "off" });
    println!(
        "check the present mode with PresentMon (as admin): \
         PresentMon --process_name DarkSoulsIII.exe --timed 10 --terminate_after_timed --output_file runs\\presentmon.csv; \
         PresentMode should be 'Hardware: Independent Flip'"
    );
}

/// The monitor's keeper (`--borderless`): applies once the window exists,
/// and again if the game puts its frame back.
pub struct Keeper {
    pid: u32,
    hwnd: Option<HWND>,
    last_check: Option<std::time::Instant>,
}

impl Keeper {
    pub fn new() -> Self {
        dpi_aware();
        Self {
            pid: 0,
            hwnd: None,
            last_check: None,
        }
    }

    /// Check (at most once a second); returns an event to log, if any.
    pub fn step(&mut self, pid: u32) -> Option<(&'static str, String)> {
        if self
            .last_check
            .is_some_and(|l| l.elapsed() < std::time::Duration::from_secs(1))
        {
            return None;
        }
        self.last_check = Some(std::time::Instant::now());
        if pid != self.pid || self.hwnd.is_none() {
            self.pid = pid;
            self.hwnd = find_window(pid);
        }
        let hwnd = self.hwnd?;
        if applied(hwnd) {
            return None;
        }
        match apply(pid, hwnd) {
            Ok(before) => {
                let m = monitor_of(hwnd)?;
                let mut d = format!("{}x{} {} Hz", m.width, m.height, m.hz);
                if !is_borderless(styles(hwnd).0) {
                    d.push_str(" (style not applied)");
                }
                // The game rendered at another size: scaling may force
                // composition (shown in the run file; `status` explains).
                if resolution_note(before, &m).is_some() {
                    d.push_str(&format!(" game {}x{}", before.0, before.1));
                }
                Some(("borderless_on", d))
            }
            Err(e) => {
                self.hwnd = None;
                Some(("borderless_error", format!("{e:#}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borderless_style_removes_only_the_frame() {
        let s = borderless_style(DS3_WINDOWED_STYLE);
        assert!(is_borderless(s));
        assert_eq!(s & 0x0400_0000, 0x0400_0000, "WS_CLIPSIBLINGS kept");
        assert!(!is_borderless(DS3_WINDOWED_STYLE));
        assert_eq!(borderless_ex_style(0x0000_0300 | 0x8), 0x8);
    }

    #[test]
    fn preference_strings_keep_other_entries() {
        assert_eq!(
            pref_set("", SWAP_UPGRADE, "1"),
            "SwapEffectUpgradeEnable=1;"
        );
        assert_eq!(
            pref_set("GpuPreference=2;", SWAP_UPGRADE, "1"),
            "GpuPreference=2;SwapEffectUpgradeEnable=1;"
        );
        assert_eq!(
            pref_set(
                "SwapEffectUpgradeEnable=0;GpuPreference=2;",
                SWAP_UPGRADE,
                "1"
            ),
            "GpuPreference=2;SwapEffectUpgradeEnable=1;"
        );
        assert_eq!(
            pref_remove("GpuPreference=2;SwapEffectUpgradeEnable=1;", SWAP_UPGRADE),
            "GpuPreference=2;"
        );
        assert_eq!(pref_remove("SwapEffectUpgradeEnable=1;", SWAP_UPGRADE), "");
        assert_eq!(
            pref_get("A=1;SwapEffectUpgradeEnable=1;", SWAP_UPGRADE),
            Some("1")
        );
        assert_eq!(pref_get("A=1;", SWAP_UPGRADE), None);
    }

    #[test]
    fn saved_state_round_trips() {
        let s = Saved {
            pid: 42,
            style: DS3_WINDOWED_STYLE,
            ex_style: 0x100,
            rect: (-8, 0, 1928, 1088),
        };
        assert_eq!(Saved::parse(&s.to_line()), Some(s));
        assert_eq!(Saved::parse("garbage"), None);
    }

    #[test]
    fn resolution_mismatch_is_reported() {
        let m = MonitorInfo {
            rect: RECT::default(),
            hz: 240,
            width: 2560,
            height: 1440,
        };
        assert!(resolution_note((2560, 1440), &m).is_none());
        // A framed full-size window squeezed by its title bar (seen live:
        // 3840x2130 on a 3840x2160 monitor) is not a smaller resolution.
        assert!(resolution_note((2560, 1410), &m).is_none());
        assert!(resolution_note((2560, 1200), &m).is_some());
        assert!(
            resolution_note((1920, 1080), &m)
                .unwrap()
                .contains("2560x1440")
        );
    }
}
