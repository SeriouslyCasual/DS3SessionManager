//! `ds3sm`: the window.
//!
//! Everything lives in the library (`src/lib.rs`, `src/gui/`); this file
//! only starts it. It must do nothing before the call: `gui_main` sets
//! process environment variables first, which is only sound before any
//! thread exists.

// A release build is a window program with no console behind it. A debug
// build keeps the console, so the monitor's messages can be read.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    ds3sm::gui_main()
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("the ds3sm window is only supported on Windows")
}
