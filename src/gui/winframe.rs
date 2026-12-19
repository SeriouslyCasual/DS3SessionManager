//! The few things the window asks Windows directly, because egui has no
//! call for them: putting the window back at a remembered position on
//! today's screens, the colour of Windows' own title bar when that fallback is
//! in use, whether Windows has animations switched on, Windows' own
//! dialog for picking a file, starting ds3sm again as administrator, and
//! bringing the window forward or minimising it (a hotkey).
//!
//! Everything here reads or sets properties of this program's own window,
//! except the file dialog, which only returns the path the user picked,
//! and the restart, which starts ds3sm's own exe and nothing else.

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_DONTADDTORECENT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
    OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetSystemMetricsForDpi,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, FindWindowExW, GA_ROOT, GWLP_HINSTANCE, GetAncestor, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_TOP, ICON_BIG, ICON_SMALL,
    IMAGE_ICON, IsIconic, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON,
    SPI_GETCLIENTAREAANIMATION, SW_MINIMIZE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW,
    SetForegroundWindow, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_SETICON,
    WindowFromPoint,
};
use windows::core::{PCWSTR, PWSTR};

/// Start this program again with administrator rights, through Windows'
/// own prompt. Only ever called from a window that has none, on the
/// user's press: the one thing started is ds3sm's own exe, with no
/// arguments. `Err` says why not (the prompt was declined, most often).
pub fn restart_elevated() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> { s.encode_wide().chain([0]).collect() };
    let (verb, file) = (wide("runas".as_ref()), wide(exe.as_os_str()));
    // The same working folder, so the new window finds the same data
    // folder; none (Windows' choice) if it can't be read.
    let dir = std::env::current_dir().ok().map(|d| wide(d.as_os_str()));
    let dir_ptr = dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr()));
    // SAFETY: the strings end in 0 and outlive the call; the parameters
    // are empty.
    let started = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    // By Windows' own rule a value above 32 means it worked.
    if started.0 as usize > 32 {
        Ok(())
    } else {
        Err("Windows did not start ds3sm as administrator.".into())
    }
}

/// Start this program again as it runs now: the same exe with `args` (the
/// window's own, never anything typed or read), the same working folder
/// (so the same data folder) and the same rights (a program started by one
/// with administrator rights has them too, with no prompt). Called on the
/// user's press of "Restart ds3sm", after the window has closed, and only
/// by a window that has no keeper (`keeper`), which otherwise starts it.
pub fn start_again(args: &[&str]) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command.args(args);
    if let Ok(dir) = std::env::current_dir() {
        command.current_dir(dir);
    }
    command.spawn().map(|_| ())
}

/// Tell Windows this program handles display scaling itself, so screen
/// positions asked for before the window exists are real pixels. The
/// window toolkit asks for the same when it starts; asking twice is
/// harmless (the second call fails and is ignored).
pub fn dpi_aware() {
    // SAFETY: a plain call with a constant; it only sets a process flag.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Whether some display still shows a window whose top-left corner was at
/// screen pixel (`x`, `y`). False after its monitor was unplugged: the
/// window then opens where Windows puts it instead of off-screen.
pub fn on_a_display(x: i32, y: i32) -> bool {
    // A point inside the title bar must be visible, not only the corner.
    let probe = POINT {
        x: x + 60,
        y: y + 12,
    };
    // SAFETY: a plain call with plain values.
    unsafe { !MonitorFromPoint(probe, MONITOR_DEFAULTTONULL).is_invalid() }
}

/// Move the window titled `title` so its top-left corner is at screen
/// pixel (`x`, `y`), keeping its size. Returns false when the window was
/// not found (it may not exist yet: call again next frame).
///
/// The position is given to Windows in pixels because the window toolkit's
/// own "open at" takes points and turns them into pixels with one
/// display's scaling for all displays: on a monitor scaled differently
/// from the main one the window landed elsewhere, or off-screen. When the
/// move takes the window to such a monitor, Windows tells the toolkit and
/// it resizes the window for that monitor's scaling.
pub fn place(title: &str, x: i32, y: i32) -> bool {
    let Some(window) = own_window(title) else {
        return false;
    };
    // SAFETY: `window` is this process's own window handle; the flags ask
    // for a move only.
    unsafe {
        let _ = SetWindowPos(
            window,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    true
}

/// For the "Show or hide ds3sm" hotkey: one press hides the window titled
/// `title` when it can be seen, and shows it when it can't.
///
/// Seen means in front, or not minimised with nothing over it
/// ([`in_view`]): beside the game on a second monitor the window is seen
/// without being in front, and one press must hide it. It is then
/// minimised without the front changing hands, so the game keeps the
/// keyboard.
///
/// Shown means restored and raised without taking the front, which is
/// enough beside the game. Only when the window is still covered after
/// that (behind the game on the same monitor) is the front taken
/// ([`take_front`]).
pub fn show_or_hide(title: &str) {
    let Some(window) = own_window(title) else {
        return;
    };
    // SAFETY: `window` is this process's own window handle; the calls only
    // show, minimise, raise or activate it.
    unsafe {
        let minimised = IsIconic(window).as_bool();
        if !minimised {
            if GetForegroundWindow() == window {
                let _ = ShowWindow(window, SW_MINIMIZE);
                return;
            }
            if in_view(window) {
                let _ = ShowWindow(window, SW_SHOWMINNOACTIVE);
                return;
            }
        }
        if minimised {
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        }
        let _ = SetWindowPos(
            window,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        if !in_view(window) {
            take_front(window);
        }
    }
}

/// Whether `window` can be seen: at its centre and near each corner, the
/// window found there is `window` itself. Points on no monitor are left
/// out; with none left the window can't be seen.
fn in_view(window: HWND) -> bool {
    let mut rect = RECT::default();
    // SAFETY: `window` is a window handle; `rect` is a local.
    if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return false;
    }
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    // Inside the frame and its rounded corners.
    let inset = 16.min(w / 4).min(h / 4);
    let (x0, x1) = (rect.left + inset, rect.right - 1 - inset);
    let (y0, y1) = (rect.top + inset, rect.bottom - 1 - inset);
    let points = [
        (rect.left + w / 2, rect.top + h / 2),
        (x0, y0),
        (x1, y0),
        (x0, y1),
        (x1, y1),
    ];
    let mut on_screen = 0;
    for (x, y) in points {
        let point = POINT { x, y };
        // SAFETY: plain calls with a point; the handle returned is only
        // compared.
        unsafe {
            if MonitorFromPoint(point, MONITOR_DEFAULTTONULL).is_invalid() {
                continue;
            }
            on_screen += 1;
            if GetAncestor(WindowFromPoint(point), GA_ROOT) != window {
                return false;
            }
        }
    }
    on_screen > 0
}

/// Bring `window` to the front. Windows lets only the program in front
/// hand the front to another window, and a key read by Raw Input does not
/// count: asked plainly, the taskbar button flashes and the window stays
/// behind. So when the plain request is not granted, this thread joins the
/// input state of the window in front for the moment of the request
/// (`AttachThreadInput`), which is what Windows asks of a program that
/// brings itself forward. No key or click is made up, and nothing of the
/// other program is read or changed.
///
/// # Safety
/// `window` must be a window of this process.
unsafe fn take_front(window: HWND) {
    // SAFETY: the caller's promise; the calls only activate the window.
    unsafe {
        let _ = SetForegroundWindow(window);
        let front = GetForegroundWindow();
        if front == window || front.is_invalid() {
            return;
        }
        let me = GetCurrentThreadId();
        let theirs = GetWindowThreadProcessId(front, None);
        if theirs == 0 || theirs == me {
            return;
        }
        if AttachThreadInput(me, theirs, true).as_bool() {
            let _ = BringWindowToTop(window);
            let _ = SetForegroundWindow(window);
            let _ = AttachThreadInput(me, theirs, false);
        }
    }
}

/// The clipboard format of UTF-16 text (`CF_UNICODETEXT`).
const UNICODE_TEXT: u32 = 13;

/// The most text taken from the clipboard, in UTF-16 units: more than any
/// field of the window holds.
const PASTE_MAX: usize = 64 * 1024;

/// Put `text` on Windows' clipboard, for every program. `false`: the
/// clipboard could not be opened or written (another program holds it).
pub fn copy_text(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = std::mem::size_of_val(wide.as_slice());
    // SAFETY: the block is allocated with room for `wide`, locked before
    // it is written and unlocked after; once the clipboard has taken it,
    // it is Windows' to free, otherwise it is freed here. The clipboard is
    // closed on every path after it was opened.
    unsafe {
        let Ok(block) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let to = GlobalLock(block).cast::<u16>();
        if to.is_null() {
            let _ = GlobalFree(Some(block));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), to, wide.len());
        let _ = GlobalUnlock(block);
        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(Some(block));
            return false;
        }
        let set = EmptyClipboard().is_ok()
            && SetClipboardData(UNICODE_TEXT, Some(HANDLE(block.0))).is_ok();
        let _ = CloseClipboard();
        if !set {
            let _ = GlobalFree(Some(block));
        }
        set
    }
}

/// The text on Windows' clipboard, if it holds any.
pub fn clipboard_text() -> Option<String> {
    // SAFETY: the clipboard's block is read only while the clipboard is
    // open and the block locked, and never past the size Windows reports.
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            let block = HGLOBAL(GetClipboardData(UNICODE_TEXT).ok()?.0);
            let units = (GlobalSize(block) / 2).min(PASTE_MAX);
            let from = GlobalLock(block).cast::<u16>();
            if from.is_null() {
                return None;
            }
            let wide = std::slice::from_raw_parts(from, units);
            let end = wide.iter().position(|&c| c == 0).unwrap_or(units);
            let text = String::from_utf16_lossy(&wide[..end]);
            let _ = GlobalUnlock(block);
            Some(text)
        })();
        let _ = CloseClipboard();
        text
    }
}

/// This process's top-level window titled `title`.
fn own_window(title: &str) -> Option<HWND> {
    let wide = wide(title);
    let mut after: Option<HWND> = None;
    // Another program (or a second ds3sm) may have a window of the same
    // title: walk them until one belongs to this process.
    for _ in 0..64 {
        // SAFETY: `wide` is a NUL-terminated string that outlives the call;
        // the other arguments are handles Windows gave us or null.
        let found =
            unsafe { FindWindowExW(None, after, PCWSTR::null(), PCWSTR(wide.as_ptr())).ok()? };
        let mut pid = 0u32;
        // SAFETY: `found` is a window handle from the call above; `pid` is
        // a local.
        unsafe {
            GetWindowThreadProcessId(found, Some(&mut pid));
            if pid == GetCurrentProcessId() {
                return Some(found);
            }
        }
        after = Some(found);
    }
    None
}

/// The number of the exe's icon group (`build.rs`, `icon_res`).
const ICON_GROUP: usize = 1;

/// Give the window titled `title` the icon stored in this exe (the build
/// puts it there as icon group 1: `build.rs`, `icon_resource`), for the
/// taskbar, Alt+Tab and Windows' own title bar. Windows picks, from the
/// icon's pictures, the one drawn for each size it asks for at the window's
/// scaling. Returns false while the window does not exist yet (call again
/// next frame); true once done, also when the exe holds no icon.
pub fn exe_icon(title: &str) -> bool {
    let Some(window) = own_window(title) else {
        return false;
    };
    // SAFETY: `window` is this process's own window. The module handle read
    // from it is the exe's; the resource is named by its number, which
    // Windows takes in place of a string pointer; a shared icon is owned by
    // Windows and never freed by us.
    unsafe {
        let module = HINSTANCE(GetWindowLongPtrW(window, GWLP_HINSTANCE) as *mut _);
        let dpi = GetDpiForWindow(window);
        for (which, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let side = GetSystemMetricsForDpi(metric, dpi);
            let name = PCWSTR(std::ptr::without_provenance(ICON_GROUP));
            if let Ok(icon) = LoadImageW(Some(module), name, IMAGE_ICON, side, side, LR_SHARED) {
                SendMessageW(
                    window,
                    WM_SETICON,
                    Some(WPARAM(which as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
        }
    }
    true
}

/// Colour Windows' own title bar of the window titled `title` to match the
/// theme (`rgb` is the bar's colour). Windows 11 takes the colour; Windows
/// 10 only the dark mode. Returns false when the window was not found (it
/// may not exist yet: call again next frame).
pub fn tint_title_bar(title: &str, rgb: [u8; 3]) -> bool {
    let Some(window) = own_window(title) else {
        return false;
    };
    let set = |attribute: DWMWINDOWATTRIBUTE, value: u32| {
        // SAFETY: the attribute's value is a 4-byte integer for both
        // attributes used here, and `value` lives across the call.
        unsafe {
            let _ = DwmSetWindowAttribute(
                window,
                attribute,
                std::ptr::from_ref(&value).cast(),
                size_of::<u32>() as u32,
            );
        }
    };
    set(DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    // A COLORREF is 0x00BBGGRR.
    let color = COLORREF(u32::from(rgb[0]) | u32::from(rgb[1]) << 8 | u32::from(rgb[2]) << 16);
    set(DWMWA_CAPTION_COLOR, color.0);
    true
}

/// Whether Windows has animations switched on (Settings, Accessibility,
/// Visual effects, "Animation effects"). True when Windows doesn't say.
pub fn windows_animations() -> bool {
    let mut on = windows::core::BOOL(1);
    // SAFETY: this query writes one BOOL through the pointer, which points
    // at a local that lives across the call.
    let asked = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    asked.is_err() || on.as_bool()
}

/// A NUL-terminated UTF-16 copy of `text`.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The filter of a file dialog as Windows wants it: pairs of a name and a
/// pattern, each ended by a NUL, the list ended by one more.
fn dialog_filter(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut out = Vec::new();
    for (name, pattern) in pairs {
        out.extend(name.encode_utf16().chain(std::iter::once(0)));
        out.extend(pattern.encode_utf16().chain(std::iter::once(0)));
    }
    out.push(0);
    out
}

/// Ask the user for one existing file with Windows' own dialog, over the
/// window titled `owner`. `filter` lists (name, pattern) pairs, such as
/// ("MaxMind database", "*.mmdb"). Returns `None` when the user cancels.
///
/// The call returns when the dialog closes, so it is made from a helper
/// thread, never from the one that draws the window. The dialog only gives
/// back a path: nothing is opened or run here.
pub fn pick_file(owner: &str, title: &str, filter: &[(&str, &str)]) -> Option<std::path::PathBuf> {
    let (title, filter) = (wide(title), dialog_filter(filter));
    // Room for the longest path Windows gives back.
    let mut file = vec![0u16; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: own_window(owner).unwrap_or_default(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        // The file must exist; the working folder is left alone (data paths
        // are resolved against it); nothing is added to "recent files".
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY
            | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    // SAFETY: every pointer in `dialog` points at a buffer above that
    // outlives the call, each NUL-terminated as the field requires, and
    // `nMaxFile` is the length of `file`.
    let picked = unsafe { GetOpenFileNameW(&mut dialog) }.as_bool();
    if !picked {
        return None;
    }
    let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    use std::os::windows::ffi::OsStringExt;
    Some(std::ffi::OsString::from_wide(&file[..len]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_filter_is_pairs_ended_by_a_double_nul() {
        let f = dialog_filter(&[("MaxMind database", "*.mmdb"), ("All files", "*.*")]);
        let text = String::from_utf16(&f).unwrap();
        assert_eq!(text, "MaxMind database\0*.mmdb\0All files\0*.*\0\0");
        assert_eq!(wide("ab"), [97, 98, 0]);
    }

    #[test]
    fn windows_answers_about_animations() {
        // Either answer is fine; the call must not fail the program.
        let _ = windows_animations();
    }

    #[test]
    fn a_position_far_off_every_screen_is_not_restored() {
        dpi_aware();
        assert!(!on_a_display(-1_000_000, -1_000_000));
    }
}
