//! The monitor's highest refresh rate while Dark Souls III is in front in
//! its own fullscreen mode (`max_refresh` in ds3sm.toml; Settings, Game).
//!
//! In fullscreen the game asks for 60 Hz, whatever the monitor can do, and
//! asks again each time it comes back to the front. A common remedy
//! on Windows 10 was to pick the higher rate in the GPU driver's "Change
//! resolution" page while the game was open, again after every Alt+Tab.
//! That page changes the display mode the way Windows' own settings do, so
//! the same is done here with the standard call
//! (`ChangeDisplaySettingsExW`), which needs no particular GPU. Verified
//! on Windows 11 with an NVIDIA card: the rate holds, and
//! comes back after Alt+Tab.
//!
//! From outside the game only: nothing is read from or written to it, and
//! the game's own switch to 60 Hz can't be prevented this way. Each change
//! of mode blanks the screen for a moment (the monitor re-syncs), so the
//! [`Holder`] reacts as soon as the game is in front rather than on the
//! monitor's poll. A change is never written to Windows' stored settings;
//! the stored mode is put back when the holder stops.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE, ENUM_REGISTRY_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsWindow,
};
use windows::core::PCWSTR;

/// One display mode, as far as this module cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub bits: u32,
    pub hz: u32,
}

/// The mode of `modes` with the size and colour depth of `now` and the
/// highest refresh rate, if that is higher than now's.
pub fn faster(now: Mode, modes: &[Mode]) -> Option<Mode> {
    modes
        .iter()
        .filter(|m| (m.width, m.height, m.bits) == (now.width, now.height, now.bits))
        .max_by_key(|m| m.hz)
        .copied()
        .filter(|m| m.hz > now.hz)
}

/// A monitor by its device name (as Windows wants it, ending in 0).
#[derive(Clone, Copy)]
struct Display {
    device: [u16; 32],
    rect: RECT,
}

impl Display {
    fn of(hwnd: HWND) -> Option<Display> {
        // SAFETY: valid window handle; MONITORINFOEXW starts with
        // MONITORINFO and cbSize tells Windows which struct it got.
        unsafe {
            let hm = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            GetMonitorInfoW(hm, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
                .as_bool()
                .then_some(Display {
                    device: mi.szDevice,
                    rect: mi.monitorInfo.rcMonitor,
                })
        }
    }

    fn read(&self, which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<Mode> {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: the device name ends in 0; the struct carries its size.
        unsafe { EnumDisplaySettingsW(PCWSTR(self.device.as_ptr()), which, &mut dm) }
            .as_bool()
            .then_some(Mode {
                width: dm.dmPelsWidth,
                height: dm.dmPelsHeight,
                bits: dm.dmBitsPerPel,
                hz: dm.dmDisplayFrequency,
            })
    }

    fn now(&self) -> Option<Mode> {
        self.read(ENUM_CURRENT_SETTINGS)
    }

    /// The mode Windows has stored for this monitor (the desktop's).
    fn stored(&self) -> Option<Mode> {
        self.read(ENUM_REGISTRY_SETTINGS)
    }

    fn modes(&self) -> Vec<Mode> {
        (0..)
            .map_while(|i| self.read(ENUM_DISPLAY_SETTINGS_MODE(i)))
            .collect()
    }

    /// Change to `mode` for now (nothing is stored). Returns Windows'
    /// answer: 0 is success.
    fn set(&self, mode: Mode) -> i32 {
        let dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY,
            dmPelsWidth: mode.width,
            dmPelsHeight: mode.height,
            dmBitsPerPel: mode.bits,
            dmDisplayFrequency: mode.hz,
            ..Default::default()
        };
        // SAFETY: the device name ends in 0; the struct outlives the call.
        unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.device.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(0),
                None,
            )
        }
        .0
    }

    /// Back to the mode Windows has stored for this monitor.
    fn restore(&self) -> i32 {
        // SAFETY: no mode given means "the stored one".
        unsafe {
            ChangeDisplaySettingsExW(PCWSTR(self.device.as_ptr()), None, None, CDS_TYPE(0), None)
        }
        .0
    }

    /// Whether `hwnd` covers this whole monitor (the game in fullscreen,
    /// or borderless).
    fn covered_by(&self, hwnd: HWND) -> bool {
        let mut r = RECT::default();
        // SAFETY: reads only; a closed window leaves the empty rectangle.
        let _ = unsafe { GetWindowRect(hwnd, &mut r) };
        let d = self.rect;
        r.left <= d.left && r.top <= d.top && r.right >= d.right && r.bottom >= d.bottom
    }
}

fn text(m: Mode) -> String {
    format!("{}x{} at {} Hz", m.width, m.height, m.hz)
}

/// Whether `hwnd` is the window in front and not minimised.
fn in_front(hwnd: HWND) -> bool {
    // SAFETY: reads only.
    unsafe { GetForegroundWindow() == hwnd && !IsIconic(hwnd).as_bool() }
}

// ---------------------------------------------------------------------------
// The holder (the monitor's `max_refresh`)
// ---------------------------------------------------------------------------

/// How often the holder looks whether the game is in front.
const IDLE_TICK: Duration = Duration::from_millis(200);
/// After the game came to the front: how often, and for how long, the
/// mode is looked at, so the game's 60 Hz is answered at once.
const FAST_TICK: Duration = Duration::from_millis(20);
const FAST_FOR: Duration = Duration::from_secs(4);
/// Otherwise the mode is looked at this often while the game is in front.
const SLOW_CHECK: Duration = Duration::from_secs(1);

/// What the holder's thread and the monitor share.
#[derive(Default)]
struct HolderState {
    stop: AtomicBool,
    pid: AtomicU32,
    events: Mutex<Vec<(&'static str, String)>>,
}

/// Keeps the game's monitor at its highest refresh rate while the game's
/// window is in front and covers the monitor. Its own thread, so the
/// game's change to 60 Hz is answered within a few hundredths of a second
/// of the game coming to the front, not on the monitor's poll. Dropping it
/// stops the thread and puts the stored mode back if it differs.
pub struct Holder {
    state: Arc<HolderState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Holder {
    pub fn start() -> Holder {
        crate::borderless::dpi_aware();
        let state = Arc::new(HolderState::default());
        let thread = {
            let state = Arc::clone(&state);
            std::thread::Builder::new()
                .name("refresh".into())
                .spawn(move || hold(&state))
                .ok()
        };
        Holder { state, thread }
    }

    /// Tell the holder which process is the game, and take what it has
    /// done since the last call (events to log).
    pub fn step(&self, pid: u32) -> Vec<(&'static str, String)> {
        self.state.pid.store(pid, Ordering::Relaxed);
        std::mem::take(&mut *self.state.events.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// The highest mode for a monitor and size, remembered: listing every mode
/// of a monitor is many calls, and the list doesn't change while it is
/// plugged in. Keyed by the monitor too: a game moved to another monitor of
/// the same size gets that monitor's highest mode.
#[derive(Default)]
struct Best {
    of: Option<([u16; 32], u32, u32, u32)>,
    mode: Option<Mode>,
}

impl Best {
    fn above(&mut self, display: &Display, now: Mode) -> Option<Mode> {
        self.above_of(display.device, now, || display.modes())
    }

    /// [`Best::above`] for the monitor named `device`, whose modes `modes`
    /// lists (called only when the monitor or size changed).
    fn above_of(
        &mut self,
        device: [u16; 32],
        now: Mode,
        modes: impl FnOnce() -> Vec<Mode>,
    ) -> Option<Mode> {
        let key = (device, now.width, now.height, now.bits);
        if self.of != Some(key) {
            self.of = Some(key);
            let top = Mode { hz: 0, ..now };
            self.mode = faster(top, &modes());
        }
        self.mode.filter(|m| m.hz > now.hz)
    }
}

/// Remember `display` as changed, once per monitor (the latest rectangle).
fn remember(changed: &mut Vec<Display>, display: Display) {
    match changed.iter_mut().find(|d| d.device == display.device) {
        Some(d) => *d = display,
        None => changed.push(display),
    }
}

fn hold(state: &HolderState) {
    let say = |kind: &'static str, detail: String| {
        state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((kind, detail));
    };
    let mut window: Option<(u32, HWND)> = None;
    let mut looked_for = Instant::now() - SLOW_CHECK;
    let mut was_front = false;
    let mut fast_until = Instant::now();
    let mut checked = Instant::now() - SLOW_CHECK;
    let mut best = Best::default();
    // Every monitor changed (the game may move between monitors).
    let mut changed: Vec<Display> = Vec::new();
    let mut refused = false;
    while !state.stop.load(Ordering::SeqCst) {
        let pid = state.pid.load(Ordering::Relaxed);
        // The game's window: found once per process, looked for again (at
        // most once a second) when it is gone.
        // SAFETY: reads only.
        if window.is_some_and(|(p, h)| p != pid || !unsafe { IsWindow(Some(h)) }.as_bool()) {
            window = None;
        }
        if window.is_none() && pid != 0 && looked_for.elapsed() >= SLOW_CHECK {
            looked_for = Instant::now();
            window = crate::borderless::find_window(pid).map(|h| (pid, h));
        }
        let front = window.is_some_and(|(_, h)| in_front(h));
        if front && !was_front {
            fast_until = Instant::now() + FAST_FOR;
        }
        was_front = front;
        let fast = front && Instant::now() < fast_until;
        if let Some((_, hwnd)) = window
            && front
            && (fast || checked.elapsed() >= SLOW_CHECK)
        {
            checked = Instant::now();
            if let Some(display) = Display::of(hwnd)
                && display.covered_by(hwnd)
                && let Some(now) = display.now()
                && let Some(top) = best.above(&display, now)
            {
                let code = display.set(top);
                if code == DISP_CHANGE_SUCCESSFUL.0 {
                    remember(&mut changed, display);
                    say("refresh_set", format!("{} -> {} Hz", text(now), top.hz));
                } else if !refused {
                    // Said once: a refusal repeats on every look.
                    refused = true;
                    say(
                        "refresh_error",
                        format!("{} -> {} Hz refused ({code})", text(now), top.hz),
                    );
                }
            }
        }
        // Without a game window there is nothing to answer quickly: wake
        // only as often as the window is looked for. `Drop` unparks the
        // thread, so stopping doesn't wait for the tick.
        let tick = if fast {
            FAST_TICK
        } else if window.is_none() {
            SLOW_CHECK
        } else {
            IDLE_TICK
        };
        std::thread::park_timeout(tick);
    }
    // The desktop's own mode again on each monitor changed, unless Windows
    // has put it back already (it does when the game leaves fullscreen).
    for display in changed {
        if display.now() != display.stored() {
            display.restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_faster_mode_keeps_the_size_and_depth() {
        let m = |width, height, bits, hz| Mode {
            width,
            height,
            bits,
            hz,
        };
        let modes = [
            m(1920, 1080, 32, 60),
            m(1920, 1080, 32, 240),
            m(1920, 1080, 16, 360),
            m(3840, 2160, 32, 144),
            m(1920, 1080, 32, 120),
        ];
        assert_eq!(
            faster(m(1920, 1080, 32, 60), &modes),
            Some(m(1920, 1080, 32, 240))
        );
        // Already the highest, or a size the list doesn't have.
        assert_eq!(faster(m(1920, 1080, 32, 240), &modes), None);
        assert_eq!(faster(m(1280, 720, 32, 60), &modes), None);
    }

    fn device(name: &str) -> [u16; 32] {
        let mut d = [0u16; 32];
        for (slot, c) in d.iter_mut().zip(name.encode_utf16()) {
            *slot = c;
        }
        d
    }

    #[test]
    fn the_best_mode_is_kept_per_monitor_and_size() {
        let m = |hz| Mode {
            width: 1920,
            height: 1080,
            bits: 32,
            hz,
        };
        let (one, two) = (device(r"\\.\DISPLAY1"), device(r"\\.\DISPLAY2"));
        let mut best = Best::default();
        let mut listed = 0;
        let mut above = |best: &mut Best, dev, now, top| {
            best.above_of(dev, now, || {
                listed += 1;
                vec![m(60), m(top)]
            })
        };
        assert_eq!(above(&mut best, one, m(60), 240), Some(m(240)));
        // Same monitor and size: the list isn't read again.
        assert_eq!(above(&mut best, one, m(60), 999), Some(m(240)));
        assert_eq!(above(&mut best, one, m(240), 999), None);
        // Another monitor of the same size: its own highest mode.
        assert_eq!(above(&mut best, two, m(60), 144), Some(m(144)));
        assert_eq!(listed, 2);
    }

    #[test]
    fn each_changed_monitor_is_remembered_once() {
        let at = |name: &str, left| Display {
            device: device(name),
            rect: RECT {
                left,
                ..Default::default()
            },
        };
        let mut changed = Vec::new();
        remember(&mut changed, at(r"\\.\DISPLAY1", 0));
        remember(&mut changed, at(r"\\.\DISPLAY2", 1920));
        remember(&mut changed, at(r"\\.\DISPLAY1", 5));
        assert_eq!(changed.len(), 2);
        assert_eq!(changed[0].device, device(r"\\.\DISPLAY1"));
        assert_eq!(changed[0].rect.left, 5, "the latest rectangle");
        assert_eq!(changed[1].device, device(r"\\.\DISPLAY2"));
    }

    #[test]
    fn a_holder_stops_when_dropped_and_changes_nothing_without_a_game() {
        let holder = Holder::start();
        assert!(holder.step(0).is_empty());
        std::thread::sleep(Duration::from_millis(50));
        assert!(holder.step(0).is_empty());
        drop(holder);
    }
}
