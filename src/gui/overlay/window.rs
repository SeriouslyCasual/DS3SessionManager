//! The Windows side of the overlay: its window, where it sits, and the
//! thread it lives on.
//!
//! The window is a layered, click-through tool window of ds3sm's own
//! (`WS_POPUP` with `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW |
//! WS_EX_NOACTIVATE`): not in Alt+Tab or the taskbar, never activated,
//! never given the mouse. Its picture is a finished canvas handed to
//! Windows with one `UpdateLayeredWindow` call (per-pixel alpha), which
//! also sets its position and size. Nothing here opens the game's process:
//! the game is only looked at as a window (its rectangle, its place in the
//! window order, whether it is minimised or in front).
//!
//! It lives on its own thread (`gui-overlay`, low priority) that sleeps in
//! `GetMessageW` and wakes only for an order from the window or a
//! notification from Windows. The cost rules it keeps, from the
//! measurements (each redraw delayed one game frame by
//! about 1.2 ms; showing and hiding upset the frame pacing for about a
//! second):
//! - no window while the block is empty, and no window is shown or hidden
//!   needlessly (only for an empty block, a minimised game, or a game that
//!   went away);
//! - an order equal to the last one makes no Windows call at all; a look
//!   that only moves the overlay moves it without drawing; a picture equal
//!   to the one held is not handed over again;
//! - the game is followed by Windows' own notifications (`SetWinEventHook`,
//!   out of context, hooked only while the window exists), filtered first
//!   thing and gathered into one wake-up: no timer, no polling;
//! - topmost only while the game is in front; otherwise the overlay sits
//!   directly above the game in the window order, never moving the game's
//!   own window.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, ClientToScreen,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush,
    HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    MonitorFromPoint, MonitorFromWindow, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    THREAD_PRIORITY_NORMAL,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GW_HWNDPREV, GWL_EXSTYLE, GetClientRect,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindow,
    MA_NOACTIVATE, MSG, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    RegisterClassExW, SET_WINDOW_POS_FLAGS, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WINDOW_EX_STYLE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DPICHANGED, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::block::Block;
use super::raster::Canvas;
use crate::config::{OverlayCorner, OverlayLook};

/// What the overlay's thread is told.
pub enum Order {
    /// Show this block with this look (an empty block: no window).
    Show(Block, Box<OverlayLook>),
    /// While no game window is found, sit on the primary monitor (the
    /// Settings page's preview) or show nothing (the rule).
    Fallback(bool),
    /// The thread ends.
    Quit,
}

/// Draws a block: given the block, the look and the pixels per point of
/// the monitor it will be on, the finished picture. Called on the
/// overlay's thread, only when a new picture is needed.
pub type Render = Box<dyn FnMut(&Block, &OverlayLook, f32) -> Canvas + Send>;

/// The overlay's thread, as the rest of ds3sm holds it. Dropping it ends
/// the thread and takes the window away.
pub struct Handle {
    orders: Sender<Order>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    /// Start the thread. `None` if the thread could not be started.
    pub fn start(render: Render) -> Option<Handle> {
        let (orders, orders_rx) = mpsc::channel();
        let (id_tx, id_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("gui-overlay".into())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: `msg` is a local the call writes into; nothing is
                // taken off the queue (the look only makes the queue exist,
                // so the window can post to it). The other call sets this
                // thread's own DPI awareness.
                let id = unsafe {
                    let _ = PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE);
                    // Physical pixels on every monitor, whatever the
                    // process says (the window process asks the same).
                    let _ =
                        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                    GetCurrentThreadId()
                };
                // The id first, at normal priority: the window waits for it.
                if id_tx.send(id).is_err() {
                    return;
                }
                // SAFETY: sets this thread's own priority through the
                // pseudo-handle of the current thread (never closed).
                // Below the game's threads, which run at normal priority
                // or above, so the overlay never takes a core from them;
                // above idle, so it still runs within moments on any PC
                // (and Windows lifts a starved thread on its own). Not
                // background mode, which also lowers memory and disk
                // priority and can hold it for seconds.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
                }
                run(&orders_rx, Worker::new(render));
            })
            .ok()?;
        let thread_id = id_rx.recv().ok()?;
        Some(Handle {
            orders,
            thread_id,
            thread: Some(thread),
        })
    }

    /// Tell the thread what to show. Never blocks. `false`: the thread has
    /// ended (its side of the channel is gone) and nothing was sent.
    #[must_use]
    pub fn send(&self, order: Order) -> bool {
        let sent = self.orders.send(order).is_ok();
        if sent {
            self.wake();
        }
        sent
    }

    /// A handle whose thread has ended, for tests.
    #[cfg(test)]
    pub(super) fn ended() -> Handle {
        let (orders, _) = mpsc::channel();
        Handle {
            orders,
            thread_id: 0,
            thread: None,
        }
    }

    /// Wake the thread to read its orders.
    fn wake(&self) {
        // SAFETY: a plain call with plain values; a thread that has ended
        // makes it fail, which is harmless.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_ORDERS, WPARAM(0), LPARAM(0));
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Some(thread) = &self.thread {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: the thread's own handle, open while `thread` lives;
            // a failure leaves its low priority, which only makes the
            // join below slower.
            unsafe {
                let _ = SetThreadPriority(HANDLE(thread.as_raw_handle()), THREAD_PRIORITY_NORMAL);
            }
        }
        // Back at normal priority first, so on a busy PC its quitting does
        // not wait behind every other thread while the window waits for it.
        let _ = self.orders.send(Order::Quit);
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------

/// A rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// Where an overlay of `size` goes in `area`: in `corner`, moved inwards
/// by `offsets` (fractions of the area's width and height), and kept
/// wholly inside the area when it fits. One larger than the area keeps
/// the chosen corner's edges and spills out on the other side.
fn place(area: Area, size: (i32, i32), corner: OverlayCorner, offsets: (f32, f32)) -> (i32, i32) {
    let (from_left, from_top) = match corner {
        OverlayCorner::TopLeft => (true, true),
        OverlayCorner::TopRight => (false, true),
        OverlayCorner::BottomLeft => (true, false),
        OverlayCorner::BottomRight => (false, false),
    };
    let axis = |start: i32, span: i32, len: i32, part: f32, from_start: bool| {
        let part = if part.is_finite() { part.max(0.0) } else { 0.0 };
        let gap = (part * span.max(0) as f32).round() as i32;
        let end = start + span - len;
        if len > span {
            return if from_start { start } else { end };
        }
        let v = if from_start { start + gap } else { end - gap };
        v.clamp(start, end)
    };
    (
        axis(area.left, area.width, size.0, offsets.0, from_left),
        axis(area.top, area.height, size.1, offsets.1, from_top),
    )
}

/// Pixels per point for a monitor of `dpi` (96: no scaling) and the
/// overlay's own size factor.
fn pixels_per_point(dpi: u32, scale: f32) -> f32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    dpi as f32 / 96.0 * scale
}

/// Where the overlay sits in the window order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    /// Above every window that is not topmost.
    Topmost,
    /// Directly above the game: over it where it is visible, behind what
    /// covers it.
    AboveGame,
}

/// The overlay's layer over a game: topmost while the game is in front, or
/// when the game is itself topmost (nothing else would put it above).
fn layer(game_in_front: bool, game_topmost: bool) -> Layer {
    if game_in_front || game_topmost {
        Layer::Topmost
    } else {
        Layer::AboveGame
    }
}

/// What is directly above the game in the window order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Above {
    /// Nothing: the game is the top window.
    Nothing,
    /// The overlay itself.
    Overlay,
    /// A topmost window (the game is the highest of the others).
    Topmost,
    /// Another window that is not topmost.
    Window,
}

/// The one move that puts the overlay directly above the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// It is there already.
    Stay,
    /// Just below the window that is above the game (`SetWindowPos` with
    /// that window as the one to insert after).
    BelowThat,
    /// At the top of the windows that are not topmost (`HWND_NOTOPMOST`),
    /// which is directly above the game when the game is the highest of
    /// them.
    TopOfOthers,
}

/// How to get directly above the game, from what is above it now and
/// whether the overlay is topmost. The game itself is never moved.
fn above_game(above: Above, overlay_topmost: bool) -> Step {
    match above {
        // The overlay is the lowest topmost window and the game the
        // highest of the rest: leaving topmost puts it right on the game.
        Above::Overlay if overlay_topmost => Step::TopOfOthers,
        Above::Overlay => Step::Stay,
        Above::Nothing | Above::Topmost => Step::TopOfOthers,
        Above::Window => Step::BelowThat,
    }
}

/// What a picture was drawn from.
#[derive(Clone, Debug, PartialEq)]
struct Drawn {
    block: Block,
    look: OverlayLook,
    ppp: f32,
}

/// What an order or a change asks of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// Nothing at all.
    Nothing,
    /// The same picture somewhere else.
    Move,
    /// A new picture.
    Render,
}

/// What it takes to go from the picture held (`drawn`) to `block` with
/// `look` at `ppp`.
fn need(drawn: &Drawn, block: &Block, look: &OverlayLook, ppp: f32) -> Need {
    if drawn.block != *block || drawn.ppp != ppp {
        return Need::Render;
    }
    if !same_picture(look, &drawn.look) {
        return Need::Render;
    }
    // Offsets compared as read (an unreadable one counts as 0).
    if look.corner == drawn.look.corner && look.offsets() == drawn.look.offsets() {
        Need::Nothing
    } else {
        Need::Move
    }
}

/// Whether two looks draw the same picture: equal but for the place
/// (corner and offsets; a NaN offset would never equal itself either).
fn same_picture(a: &OverlayLook, b: &OverlayLook) -> bool {
    let strip = |l: &OverlayLook| OverlayLook {
        corner: OverlayCorner::TopLeft,
        offset_x: 0.0,
        offset_y: 0.0,
        ..l.clone()
    };
    strip(a) == strip(b)
}

// ---------------------------------------------------------------------------
// Notifications from Windows
// ---------------------------------------------------------------------------

/// Wakes the thread to read its orders.
const WM_ORDERS: u32 = WM_APP;
/// Wakes the thread for the notifications gathered in `PENDING`.
const WM_EVENTS: u32 = WM_APP + 1;

/// What the notifications say happened, gathered between two wake-ups.
const MOVED: u32 = 1;
const FRONT: u32 = 2;
const MINIMISED: u32 = 4;
const GONE: u32 = 8;
/// The overlay's own window was told of a new scale (`WM_DPICHANGED`).
const SCALED: u32 = 16;

thread_local! {
    /// The game's window the hooks watch (null: none).
    static WATCHED: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// The notifications not yet handled (a wake-up is posted with the
    /// first).
    static PENDING: Cell<u32> = const { Cell::new(0) };
}

/// One notification. Out-of-context hooks call it on this thread, inside
/// `GetMessageW`. It only filters and notes what happened; the work is done
/// on the wake-up it posts, once for any number of notifications.
unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    let game = WATCHED.try_with(Cell::get).unwrap_or_default();
    let bit = match event {
        EVENT_SYSTEM_FOREGROUND => FRONT,
        _ if game.is_invalid() || hwnd != game => return,
        EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND => MINIMISED,
        _ if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 => return,
        EVENT_OBJECT_LOCATIONCHANGE => MOVED,
        EVENT_OBJECT_DESTROY => GONE,
        _ => return,
    };
    note(bit);
}

/// Note what happened in `PENDING`, and post the wake-up with the first.
fn note(bit: u32) {
    let Ok(before) = PENDING.try_with(|p| p.replace(p.get() | bit)) else {
        return;
    };
    if before == 0 {
        // SAFETY: a plain call with plain values, to this thread's queue.
        let posted =
            unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_EVENTS, WPARAM(0), LPARAM(0)) };
        if posted.is_err() {
            // No wake-up is coming: let the next notification try again.
            let _ = PENDING.try_with(|p| p.set(0));
        }
    }
}

/// The notifications gathered since the last call.
fn take_pending() -> u32 {
    PENDING.try_with(|p| p.replace(0)).unwrap_or(0)
}

/// The hooks that follow the game; dropped, they are undone.
struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    /// Follow `game`: its moves, minimising and end, limited to its
    /// window's process and thread; and which window comes to the front,
    /// system-wide.
    fn on(game: &Game) -> Hooks {
        let _ = WATCHED.try_with(|g| g.set(game.hwnd));
        let scoped = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let (pid, tid) = (game.pid, game.tid);
        let mut list = Vec::with_capacity(4);
        for (first, last, pid, tid, flags) in [
            (
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                pid,
                tid,
                scoped,
            ),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY, pid, tid, scoped),
            (
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                pid,
                tid,
                scoped,
            ),
            // Own process included: ds3sm's own window coming to the front
            // must take the overlay out of topmost too.
            (
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            ),
        ] {
            // SAFETY: `on_event` is a plain function that lives as long as
            // the program; out of context, it is called on this thread's
            // message loop only, and the hook is undone in `drop` on this
            // same thread.
            let hook =
                unsafe { SetWinEventHook(first, last, None, Some(on_event), pid, tid, flags) };
            if !hook.is_invalid() {
                list.push(hook);
            }
        }
        Hooks(list)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            // SAFETY: a hook made by this thread and not yet undone.
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        let _ = WATCHED.try_with(|g| g.set(HWND::default()));
        let _ = take_pending();
    }
}

// ---------------------------------------------------------------------------
// The window and its picture
// ---------------------------------------------------------------------------

/// The overlay window's class.
const CLASS: PCWSTR = w!("ds3sm-overlay");

/// The extended styles the window must keep.
const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(
    WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0,
);

/// The window procedure: the mouse passes through and the window is never
/// activated.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Windows' scaling of its monitor changed (or it is on another
        // one): drawn again at the new scale on the next wake-up.
        WM_DPICHANGED => {
            note(SCALED);
            LRESULT(0)
        }
        // SAFETY: the arguments of the message being handled, passed on.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// This program's module, for the window class.
fn instance() -> HINSTANCE {
    // SAFETY: a plain call; no name asks for the program's own module.
    unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map(|m| HINSTANCE(m.0))
        .unwrap_or_default()
}

/// Register the window class (the first time; a second try fails
/// harmlessly).
fn register_class() {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: a filled-in structure whose strings are constants; the
    // procedure is a plain function that lives as long as the program.
    unsafe {
        RegisterClassExW(&class);
    }
}

/// A window of the overlay's class; dropped, it is destroyed.
struct Window(HWND);

impl Window {
    /// A hidden window with these extended styles, at no size.
    fn new(ex: WINDOW_EX_STYLE) -> Option<Window> {
        register_class();
        // SAFETY: the class is registered above with this module; no
        // parent, menu or creation data.
        unsafe {
            CreateWindowExW(
                ex,
                CLASS,
                w!("ds3sm overlay"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance()),
                None,
            )
        }
        .ok()
        .map(Window)
    }

    /// Hand the surface's picture to Windows, at `pos` with `size`: one
    /// call.
    fn update(&self, surface: &Surface, pos: (i32, i32), size: (i32, i32)) -> bool {
        let dst = POINT { x: pos.0, y: pos.1 };
        let sz = SIZE {
            cx: size.0,
            cy: size.1,
        };
        let src = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: the window is this thread's; the memory DC holds a DIB
        // of exactly `size`; the structures are locals that outlive the
        // call.
        unsafe {
            UpdateLayeredWindow(
                self.0,
                None,
                Some(&dst),
                Some(&sz),
                Some(surface.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
        .is_ok()
    }

    /// Set its place in the window order, position and showing, without
    /// activating it.
    fn set(&self, after: Option<HWND>, pos: (i32, i32), flags: SET_WINDOW_POS_FLAGS) {
        let order = if after.is_none() {
            SWP_NOZORDER
        } else {
            SET_WINDOW_POS_FLAGS(0)
        };
        // SAFETY: the window is this thread's; `after` is only named as a
        // place in the order (one that has gone makes the call fail). The
        // size is never changed here.
        unsafe {
            let _ = SetWindowPos(
                self.0,
                after,
                pos.0,
                pos.1,
                0,
                0,
                flags | order | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    /// Move it, keeping its size, place in the order and picture.
    fn move_to(&self, pos: (i32, i32)) {
        self.set(None, pos, SET_WINDOW_POS_FLAGS(0));
    }

    /// Show it without changing its place in the order.
    fn show(&self) {
        self.set(None, (0, 0), SWP_NOMOVE | SWP_SHOWWINDOW);
    }

    fn hide(&self) {
        // SAFETY: the window is this thread's.
        unsafe {
            let _ = ShowWindow(self.0, SW_HIDE);
        }
    }

    /// To the top of the topmost windows, shown too if `show`.
    fn topmost(&self, show: bool) {
        let shown = if show {
            SWP_SHOWWINDOW
        } else {
            SET_WINDOW_POS_FLAGS(0)
        };
        self.set(Some(HWND_TOPMOST), (0, 0), SWP_NOMOVE | shown);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the window was made by this thread and not yet destroyed.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Whether a window is topmost.
fn is_topmost(hwnd: HWND) -> bool {
    // SAFETY: a read of a window's extended style; an invalid handle reads 0.
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    ex & WS_EX_TOPMOST.0 != 0
}

/// What is directly above `game`, and that window.
fn above(overlay: &Window, game: HWND) -> (Above, HWND) {
    // SAFETY: a read of the window order.
    match unsafe { GetWindow(game, GW_HWNDPREV) } {
        Err(_) => (Above::Nothing, HWND::default()),
        Ok(w) if w == overlay.0 => (Above::Overlay, w),
        Ok(w) if is_topmost(w) => (Above::Topmost, w),
        Ok(w) => (Above::Window, w),
    }
}

/// Put `overlay` directly above `game` in the window order, out of
/// topmost, without moving the game's window. Leaving topmost has been
/// seen to drop the tool-window style (DS3ConnectionInfo's note), so the
/// styles are checked and set again.
fn put_above(overlay: &Window, game: HWND) {
    let order = |after| overlay.set(Some(after), (0, 0), SWP_NOMOVE);
    let (what, window) = above(overlay, game);
    match above_game(what, is_topmost(overlay.0)) {
        Step::Stay => return,
        Step::TopOfOthers => order(HWND_NOTOPMOST),
        Step::BelowThat => {
            order(window);
            if is_topmost(overlay.0) {
                // Windows kept it topmost: out of topmost first, then
                // below whatever is above the game now.
                order(HWND_NOTOPMOST);
                if let (Above::Window, window) = above(overlay, game) {
                    order(window);
                }
            }
        }
    }
    // SAFETY: a read of this thread's own window's extended style.
    let ex = unsafe { GetWindowLongPtrW(overlay.0, GWL_EXSTYLE) } as u32;
    if ex & EX_STYLE.0 != EX_STYLE.0 {
        // SAFETY: this thread's own window; the styles it was made with.
        unsafe {
            SetWindowLongPtrW(overlay.0, GWL_EXSTYLE, (ex | EX_STYLE.0) as isize);
        }
    }
}

/// The memory DC and the 32-bit top-down DIB the picture is handed over
/// from, kept between redraws. Dropped, both are deleted.
struct Surface {
    dc: HDC,
    /// The DC's own bitmap, put back before the DIB is deleted.
    old: HGDIOBJ,
    dib: Option<Dib>,
}

struct Dib {
    bitmap: HBITMAP,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl Surface {
    fn new() -> Option<Surface> {
        // SAFETY: a plain call; a DC like the screen's.
        let dc = unsafe { CreateCompatibleDC(None) };
        (!dc.is_invalid()).then_some(Surface {
            dc,
            old: HGDIOBJ::default(),
            dib: None,
        })
    }

    /// Take in the canvas's pixels (already premultiplied BGRA, the DIB's
    /// own order). `Some(true)`: the picture changed; `Some(false)`: it is
    /// the one held; `None`: no DIB could be made.
    fn load(&mut self, canvas: &Canvas) -> Option<bool> {
        let (width, height) = (canvas.width() as i32, canvas.height() as i32);
        let n = width as usize * height as usize;
        let src = canvas.pixels();
        if src.len() != n {
            return None;
        }
        let fresh = !self
            .dib
            .as_ref()
            .is_some_and(|d| d.width == width && d.height == height);
        if fresh {
            self.free();
            self.make(width, height)?;
        }
        let dib = self.dib.as_ref()?;
        // SAFETY: GDI is done with the bits once flushed; `bits` points at
        // the DIB's `width * height` pixels, which live until `free`, and
        // nothing else touches them meanwhile.
        unsafe {
            let _ = GdiFlush();
            let held = std::slice::from_raw_parts_mut(dib.bits, n);
            if !fresh && held == src {
                return Some(false);
            }
            std::ptr::copy_nonoverlapping(src.as_ptr(), held.as_mut_ptr(), n);
        }
        Some(true)
    }

    /// A DIB of this size, selected into the DC.
    fn make(&mut self, width: i32, height: i32) -> Option<()> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative: top row first, as the canvas is.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a filled-in header for a 32-bit DIB; `bits` is a local
        // the call writes the pixels' address into.
        let bitmap =
            unsafe { CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .ok()?;
        if bits.is_null() {
            // SAFETY: the bitmap was just made and is selected nowhere.
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
            return None;
        }
        // SAFETY: the DC and the bitmap are this surface's own.
        let old = unsafe { SelectObject(self.dc, bitmap.into()) };
        if self.old.is_invalid() {
            self.old = old;
        }
        self.dib = Some(Dib {
            bitmap,
            bits: bits.cast(),
            width,
            height,
        });
        Some(())
    }

    /// Delete the DIB, the DC's own bitmap put back first.
    fn free(&mut self) {
        if let Some(dib) = self.dib.take() {
            // SAFETY: the DC and the bitmap are this surface's own; the
            // bitmap is deleted once the DC no longer holds it.
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(dib.bitmap.into());
            }
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.free();
        // SAFETY: the DC was made by `new` and holds no DIB any more.
        unsafe {
            let _ = DeleteDC(self.dc);
        }
    }
}

// ---------------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------------

/// The game's window, and the process and thread it belongs to.
#[derive(Clone, Copy)]
struct Game {
    hwnd: HWND,
    pid: u32,
    tid: u32,
}

impl Game {
    /// Look the game's window up (a process list, then its windows).
    fn find() -> Option<Game> {
        let pid = crate::win::find_process(crate::win::DS3_EXE)?;
        let hwnd = crate::borderless::find_window(pid)?;
        let mut owner = 0u32;
        // SAFETY: a read of which thread and process a window belongs to;
        // `owner` is a local the call writes into.
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        (tid != 0 && owner == pid).then_some(Game { hwnd, pid, tid })
    }

    fn alive(&self) -> bool {
        // SAFETY: a plain check of a window handle.
        unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }

    fn minimised(&self) -> bool {
        // SAFETY: a plain read of a window's state.
        unsafe { IsIconic(self.hwnd) }.as_bool()
    }

    /// Whether a window of the game's process is in front.
    fn in_front(&self) -> bool {
        let mut pid = 0u32;
        // SAFETY: plain reads; `pid` is a local written by the second.
        unsafe {
            let front = GetForegroundWindow();
            if front.is_invalid() {
                return false;
            }
            GetWindowThreadProcessId(front, Some(&mut pid));
        }
        pid == self.pid
    }

    /// Its client rectangle on the screen (`None` while minimised).
    fn area(&self) -> Option<Area> {
        if self.minimised() {
            return None;
        }
        let mut rect = RECT::default();
        let mut corner = POINT::default();
        // SAFETY: reads of the window's geometry into locals.
        let ok = unsafe {
            GetClientRect(self.hwnd, &mut rect).is_ok()
                && ClientToScreen(self.hwnd, &mut corner).as_bool()
        };
        ok.then_some(Area {
            left: corner.x,
            top: corner.y,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        })
    }
}

/// The effective DPI of a monitor (96 if it cannot be read).
fn monitor_dpi(monitor: HMONITOR) -> u32 {
    let (mut x, mut y) = (0u32, 0u32);
    // SAFETY: a read into locals.
    let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok();
    if ok && x > 0 { x } else { 96 }
}

/// Where the overlay is to go: the area it sits in (`None`: unknown now,
/// the game is minimised) and that area's monitor.
struct Target {
    area: Option<Area>,
    monitor: HMONITOR,
}

/// The overlay's window and everything that goes with it while it exists.
/// The fields are dropped in order: the hooks first, then the window, then
/// its picture.
struct Screen {
    _hooks: Option<Hooks>,
    window: Window,
    surface: Surface,
    /// What the picture held was drawn from.
    drawn: Drawn,
    dpi: u32,
    pos: (i32, i32),
    size: (i32, i32),
    layer: Option<Layer>,
    visible: bool,
}

/// The thread's state.
struct Worker {
    render: Render,
    /// With no game window, sit on the primary monitor ([`Order::Fallback`]).
    fallback: bool,
    /// The last block asked for (never empty) and its look.
    want: Option<(Block, Box<OverlayLook>)>,
    /// The game's window, while known.
    game: Option<Game>,
    /// The window, while there is one.
    screen: Option<Screen>,
}

impl Worker {
    fn new(render: Render) -> Worker {
        Worker {
            render,
            fallback: false,
            want: None,
            game: None,
            screen: None,
        }
    }

    /// An order to show a block.
    fn show(&mut self, block: Block, look: Box<OverlayLook>) {
        if block.is_empty() {
            self.want = None;
            self.screen = None;
            return;
        }
        // The same as on screen: not one Windows call.
        let same = self.screen.as_ref().is_some_and(|s| {
            need(
                &s.drawn,
                &block,
                &look,
                pixels_per_point(s.dpi, look.scale()),
            ) == Need::Nothing
        });
        self.want = Some((block, look));
        if !same {
            self.update();
        }
    }

    /// What the notifications gathered since the last wake-up say.
    fn events(&mut self, bits: u32) {
        let (Some(game), Some(screen)) = (self.game, self.screen.as_mut()) else {
            // With no game (the preview on the primary monitor) only a new
            // scale matters.
            if bits & SCALED != 0 && self.screen.is_some() {
                self.update();
            }
            return;
        };
        if bits & GONE != 0 || !game.alive() {
            self.screen = None;
            self.game = None;
            // The game may have made a new window while it runs on: looked
            // up again at once, not at the next change of the block.
            self.update();
            return;
        }
        if bits & MINIMISED != 0 && game.minimised() {
            if screen.visible {
                screen.window.hide();
                screen.visible = false;
            }
            return;
        }
        if bits & (MOVED | MINIMISED | SCALED) != 0 {
            self.update();
        }
        // Also when the game came back from minimised with nothing new to
        // draw: the overlay is hidden and has to be shown again.
        let hidden = self.screen.as_ref().is_some_and(|s| !s.visible);
        if bits & FRONT != 0 || hidden {
            self.arrange(bits & FRONT != 0);
        }
    }

    /// An order to use the primary monitor, or not, while no game window
    /// is found.
    fn fall_back(&mut self, on: bool) {
        if self.fallback != on {
            self.fallback = on;
            self.update();
        }
    }

    /// The primary monitor, whole: what a borderless game covers, so each
    /// corner is where it will be over the game (the taskbar is not left
    /// out).
    fn primary() -> Target {
        // SAFETY: plain reads of the primary monitor's size (in pixels:
        // this thread is DPI aware) and of its handle.
        let (width, height, monitor) = unsafe {
            (
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
                MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            )
        };
        Target {
            area: Some(Area {
                left: 0,
                top: 0,
                width,
                height,
            }),
            monitor,
        }
    }

    /// Where the overlay goes now: the game's window (looked up when none
    /// is known or it has gone) or, for the preview with no game, the
    /// primary monitor. `None`: no game.
    fn target(&mut self) -> Option<Target> {
        if !self.game.is_some_and(|g| g.alive()) {
            let found = Game::find();
            if self.game.is_some() || found.is_some() {
                // A window that followed a game now gone goes with it, and
                // one on the primary monitor gives way to the game's (a
                // new one has the game's notifications).
                self.screen = None;
            }
            self.game = found;
        }
        let Some(game) = self.game else {
            return self.fallback.then(Self::primary);
        };
        // SAFETY: a read of which monitor a window is on.
        let monitor = unsafe { MonitorFromWindow(game.hwnd, MONITOR_DEFAULTTONEAREST) };
        Some(Target {
            area: game.area(),
            monitor,
        })
    }

    /// Bring the window in line with what is wanted and where the game is:
    /// a new picture only when needed, else a move only when needed.
    fn update(&mut self) {
        let Some((block, look)) = self.want.take() else {
            self.screen = None;
            return;
        };
        self.update_with(&block, &look);
        self.want = Some((block, look));
    }

    fn update_with(&mut self, block: &Block, look: &OverlayLook) {
        let Some(target) = self.target() else {
            self.screen = None;
            return;
        };
        // Read each time (one cheap call): Windows' scaling can change on
        // the same monitor, and a new one draws a new picture.
        let dpi = monitor_dpi(target.monitor);
        let ppp = pixels_per_point(dpi, look.scale());
        let now = self
            .screen
            .as_ref()
            .map_or(Need::Render, |s| need(&s.drawn, block, look, ppp));
        let spot = |size| {
            target
                .area
                .map(|a| place(a, size, look.corner, look.offsets()))
        };
        if now != Need::Render {
            let Some(screen) = self.screen.as_mut() else {
                return;
            };
            screen.dpi = dpi;
            screen.drawn.look = look.clone();
            if let Some(pos) = spot(screen.size).filter(|p| *p != screen.pos) {
                screen.window.move_to(pos);
                screen.pos = pos;
            }
            return;
        }
        // A new picture.
        let Some(canvas) = draw(&mut self.render, block, look, ppp) else {
            self.screen = None;
            return;
        };
        if self.screen.is_none() {
            self.screen = self.open(dpi, block, look, ppp);
        }
        let Some(screen) = self.screen.as_mut() else {
            return;
        };
        let size = (canvas.width() as i32, canvas.height() as i32);
        let pos = spot(size).unwrap_or(screen.pos);
        let Some(changed) = screen.surface.load(&canvas) else {
            self.screen = None;
            return;
        };
        if changed || size != screen.size {
            if !screen.window.update(&screen.surface, pos, size) {
                self.screen = None;
                return;
            }
        } else if pos != screen.pos {
            screen.window.move_to(pos);
        }
        screen.pos = pos;
        screen.size = size;
        screen.dpi = dpi;
        screen.drawn = Drawn {
            block: block.clone(),
            look: look.clone(),
            ppp,
        };
        if !screen.visible {
            self.arrange(false);
        }
    }

    /// A new window, hidden until its first picture is in.
    fn open(&self, dpi: u32, block: &Block, look: &OverlayLook, ppp: f32) -> Option<Screen> {
        let window = Window::new(EX_STYLE)?;
        let surface = Surface::new()?;
        Some(Screen {
            _hooks: self.game.as_ref().map(Hooks::on),
            window,
            surface,
            drawn: Drawn {
                block: block.clone(),
                look: look.clone(),
                ppp,
            },
            dpi,
            pos: (0, 0),
            size: (0, 0),
            layer: None,
            visible: false,
        })
    }

    /// Set the window's place in the order, and show it if it is hidden
    /// and the game is not minimised. `front`: the window in front just
    /// changed.
    fn arrange(&mut self, front: bool) {
        let game = self.game;
        let Some(screen) = self.screen.as_mut() else {
            return;
        };
        if game.is_some_and(|g| g.minimised()) {
            return;
        }
        let want = match game {
            Some(g) => layer(g.in_front(), is_topmost(g.hwnd)),
            // On the primary monitor with no game: above everything.
            None => Layer::Topmost,
        };
        let show = !screen.visible;
        match (want, game) {
            (Layer::AboveGame, Some(g)) => {
                put_above(&screen.window, g.hwnd);
                if show {
                    screen.window.show();
                }
            }
            _ => {
                // Again on every change of the window in front: another
                // topmost window may have come over it meanwhile.
                if show || front || screen.layer != Some(Layer::Topmost) {
                    screen.window.topmost(show);
                }
            }
        }
        screen.layer = Some(want);
        screen.visible = true;
    }
}

/// The picture for a block, or `None` if the drawing failed (a panic in
/// `render`, caught here so the thread lives on) or gave nothing usable.
fn draw(render: &mut Render, block: &Block, look: &OverlayLook, ppp: f32) -> Option<Canvas> {
    let canvas = catch_unwind(AssertUnwindSafe(|| render(block, look, ppp))).ok()?;
    let (w, h) = (canvas.width(), canvas.height());
    let fits = (1..=16_384).contains(&w) && (1..=16_384).contains(&h);
    (fits && canvas.pixels().len() == w as usize * h as usize).then_some(canvas)
}

/// The thread: follow the orders and the notifications until told to end.
/// Leaving (also by a panic) drops the worker, which unhooks, destroys the
/// window and deletes its picture.
fn run(orders: &Receiver<Order>, mut worker: Worker) {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a local the call writes into; it waits for the
        // next message of this thread or its window, with no timeout.
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 == 0 || got.0 == -1 {
            return;
        }
        match msg.message {
            WM_ORDERS if msg.hwnd.is_invalid() => {
                // Only the latest of several orders counts.
                let mut last = None;
                loop {
                    match orders.try_recv() {
                        Ok(Order::Show(block, look)) => last = Some((block, look)),
                        Ok(Order::Fallback(on)) => worker.fall_back(on),
                        Ok(Order::Quit) | Err(TryRecvError::Disconnected) => return,
                        Err(TryRecvError::Empty) => break,
                    }
                }
                if let Some((block, look)) = last {
                    worker.show(block, look);
                }
            }
            WM_EVENTS if msg.hwnd.is_invalid() => worker.events(take_pending()),
            _ => {
                // SAFETY: the message just taken, for this thread's window.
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;

    const AREA: Area = Area {
        left: 100,
        top: 50,
        width: 1000,
        height: 500,
    };

    #[test]
    fn every_corner_with_and_without_offsets() {
        let size = (200, 100);
        let at = |corner, offsets| place(AREA, size, corner, offsets);
        assert_eq!(at(OverlayCorner::TopLeft, (0.0, 0.0)), (100, 50));
        assert_eq!(at(OverlayCorner::TopRight, (0.0, 0.0)), (900, 50));
        assert_eq!(at(OverlayCorner::BottomLeft, (0.0, 0.0)), (100, 450));
        assert_eq!(at(OverlayCorner::BottomRight, (0.0, 0.0)), (900, 450));
        // 1.5 % of 1000 is 15; 2.5 % of 500 is 12.5, rounded to 13.
        let o = (0.015, 0.025);
        assert_eq!(at(OverlayCorner::TopLeft, o), (115, 63));
        assert_eq!(at(OverlayCorner::TopRight, o), (885, 63));
        assert_eq!(at(OverlayCorner::BottomLeft, o), (115, 437));
        assert_eq!(at(OverlayCorner::BottomRight, o), (885, 437));
    }

    #[test]
    fn offsets_are_clamped_and_unreadable_ones_count_as_none() {
        let size = (200, 100);
        // Offsets that would push it out stop at the far edge.
        assert_eq!(
            place(AREA, size, OverlayCorner::TopLeft, (0.95, 0.95)),
            (900, 450)
        );
        assert_eq!(
            place(AREA, size, OverlayCorner::BottomRight, (0.95, 0.95)),
            (100, 50)
        );
        assert_eq!(
            place(AREA, size, OverlayCorner::TopRight, (f32::NAN, -1.0)),
            (900, 50)
        );
        // The look's own reading keeps them within 45 %.
        let look = OverlayLook {
            offset_x: 300.0,
            offset_y: f32::INFINITY,
            ..Default::default()
        };
        assert_eq!(look.offsets(), (0.45, 0.0));
    }

    #[test]
    fn a_canvas_larger_than_the_game_keeps_the_corner() {
        let big = (1200, 600);
        let at = |corner| place(AREA, big, corner, (0.1, 0.1));
        assert_eq!(at(OverlayCorner::TopLeft), (100, 50));
        assert_eq!(at(OverlayCorner::TopRight), (-100, 50));
        assert_eq!(at(OverlayCorner::BottomRight), (-100, -50));
        // Larger one way only: the other way still fits and is clamped.
        assert_eq!(
            place(AREA, (1200, 100), OverlayCorner::BottomLeft, (0.0, 0.9)),
            (100, 50)
        );
        // A game with no size.
        let none = Area {
            width: 0,
            height: 0,
            ..AREA
        };
        assert_eq!(
            place(none, (10, 10), OverlayCorner::TopLeft, (0.1, 0.1)),
            (100, 50)
        );
    }

    #[test]
    fn dpi_to_pixels_per_point() {
        assert_eq!(pixels_per_point(96, 1.0), 1.0);
        assert_eq!(pixels_per_point(144, 1.0), 1.5);
        assert_eq!(pixels_per_point(192, 1.5), 3.0);
        assert_eq!(pixels_per_point(0, 1.0), 1.0);
        let look = OverlayLook {
            scale_percent: 10_000,
            ..Default::default()
        };
        assert_eq!(pixels_per_point(96, look.scale()), 2.5);
    }

    #[test]
    fn topmost_only_while_the_game_is_in_front() {
        assert_eq!(layer(true, false), Layer::Topmost);
        assert_eq!(layer(false, false), Layer::AboveGame);
        assert_eq!(layer(false, true), Layer::Topmost);
    }

    #[test]
    fn directly_above_the_game_without_moving_it() {
        // Another program in front of the game: just below it.
        assert_eq!(above_game(Above::Window, true), Step::BelowThat);
        assert_eq!(above_game(Above::Window, false), Step::BelowThat);
        // Already there.
        assert_eq!(above_game(Above::Overlay, false), Step::Stay);
        // The lowest topmost window, right above the game: leave topmost.
        assert_eq!(above_game(Above::Overlay, true), Step::TopOfOthers);
        // The game is the highest of the windows that are not topmost.
        assert_eq!(above_game(Above::Topmost, true), Step::TopOfOthers);
        assert_eq!(above_game(Above::Topmost, false), Step::TopOfOthers);
        assert_eq!(above_game(Above::Nothing, true), Step::TopOfOthers);
    }

    fn block(text: &str) -> Block {
        Block {
            status: Some(text.into()),
            ..Default::default()
        }
    }

    #[test]
    fn redrawn_only_when_the_picture_changes() {
        let look = OverlayLook::default();
        let drawn = Drawn {
            block: block("a"),
            look: look.clone(),
            ppp: 1.5,
        };
        assert_eq!(need(&drawn, &block("a"), &look, 1.5), Need::Nothing);
        assert_eq!(need(&drawn, &block("b"), &look, 1.5), Need::Render);
        assert_eq!(need(&drawn, &block("a"), &look, 2.0), Need::Render);
        // Place only: a move.
        let moved = OverlayLook {
            corner: OverlayCorner::BottomLeft,
            offset_x: 7.0,
            ..look.clone()
        };
        assert_eq!(need(&drawn, &block("a"), &moved, 1.5), Need::Move);
        // Place and picture: a new picture.
        let both = OverlayLook {
            opacity_percent: 30,
            ..moved.clone()
        };
        assert_eq!(need(&drawn, &block("a"), &both, 1.5), Need::Render);
        let bigger = OverlayLook {
            scale_percent: 150,
            ..look.clone()
        };
        assert_eq!(need(&drawn, &block("a"), &bigger, 1.5), Need::Render);
        // An unreadable offset is no reason to move or draw again.
        let odd = OverlayLook {
            offset_x: f32::NAN,
            ..look.clone()
        };
        let drawn_odd = Drawn {
            look: odd.clone(),
            ..drawn.clone()
        };
        assert_eq!(need(&drawn_odd, &block("a"), &odd, 1.5), Need::Nothing);
    }

    /// The window order as Windows really keeps it, with hidden windows of
    /// this test's own (no game, nothing shown).
    #[test]
    fn put_above_leaves_topmost_and_sits_on_the_game() {
        let game = Window::new(WS_EX_TOOLWINDOW).expect("window");
        let other = Window::new(WS_EX_TOOLWINDOW).expect("window");
        let overlay = Window::new(WINDOW_EX_STYLE(EX_STYLE.0 | WS_EX_TOPMOST.0)).expect("window");
        // SAFETY: a read of the window order.
        let prev = |w: &Window| unsafe { GetWindow(w.0, GW_HWNDPREV) }.ok();
        // The newer window is above the game.
        assert_eq!(prev(&game), Some(other.0));
        assert!(is_topmost(overlay.0));
        put_above(&overlay, game.0);
        assert_eq!(prev(&game), Some(overlay.0));
        assert_eq!(prev(&overlay), Some(other.0));
        assert!(!is_topmost(overlay.0));
        // SAFETY: a read of the window's extended style.
        let ex = unsafe { GetWindowLongPtrW(overlay.0, GWL_EXSTYLE) } as u32;
        assert_eq!(ex & EX_STYLE.0, EX_STYLE.0);
        // Asked again: it stays.
        put_above(&overlay, game.0);
        assert_eq!(prev(&game), Some(overlay.0));
        // The game the highest of the rest, the overlay topmost again.
        other.set(Some(game.0), (0, 0), SWP_NOMOVE);
        overlay.topmost(false);
        assert!(is_topmost(overlay.0));
        put_above(&overlay, game.0);
        assert_eq!(prev(&game), Some(overlay.0));
        assert!(!is_topmost(overlay.0));
    }

    /// Shows a small, fully transparent window on the primary monitor for
    /// under a second. Run with `-- --ignored`.
    #[test]
    #[ignore]
    fn the_thread_draws_once_per_change_and_ends_cleanly() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let render: Render = Box::new(move |block: &Block, _: &OverlayLook, ppp: f32| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert!(ppp > 0.0);
            if block.status.as_deref() == Some("panic") {
                panic!("a drawing that fails");
            }
            Canvas::new(64, 24)
        });
        let handle = Handle::start(render).expect("thread");
        // No game: the primary monitor.
        assert!(handle.send(Order::Fallback(true)));
        let found = || {
            // SAFETY: a lookup by class name.
            unsafe { FindWindowW(CLASS, PCWSTR::null()) }.is_ok()
        };
        let wait = || std::thread::sleep(Duration::from_millis(120));
        let look = || Box::new(OverlayLook::default());
        assert!(handle.send(Order::Show(block("a"), look())));
        assert!(handle.send(Order::Show(block("a"), look())));
        wait();
        assert!(handle.send(Order::Show(block("a"), look())));
        wait();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "an equal order draws nothing"
        );
        assert!(found(), "the window exists");
        // A move only: no drawing.
        let moved = OverlayLook {
            corner: OverlayCorner::BottomRight,
            ..OverlayLook::default()
        };
        assert!(handle.send(Order::Show(block("a"), Box::new(moved))));
        wait();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a move draws nothing");
        // A drawing that panics: no window, and the thread lives on.
        assert!(handle.send(Order::Show(block("panic"), look())));
        wait();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!found(), "no window after a failed drawing");
        assert!(handle.send(Order::Show(block("b"), look())));
        wait();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(found());
        // Empty: no window.
        assert!(handle.send(Order::Show(Block::default(), look())));
        wait();
        assert!(!found(), "no window for an empty block");
        drop(handle);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
