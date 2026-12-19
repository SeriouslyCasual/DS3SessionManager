//! The crash log: when ds3sm fails, what failed and where, written to
//! `crash.log` in the data folder so it can be read later or sent along
//! with a report.
//!
//! The window is a program without a console, so a failure would otherwise
//! leave nothing behind. Three things are written down:
//!
//! - **A panic** (Rust's word for a bug the program stops at): on any
//!   thread, in the window or the keeper. A *panic hook* is a function the
//!   standard library calls at that moment, before the thread unwinds;
//!   ours writes the entry and then calls the hook that was there before.
//! - **A window that could not start** ([`error`]): the error the window's
//!   start returned (no graphics driver, say).
//! - **A window that Windows ended** ([`ended`]): an access violation, a
//!   stack overflow and the like stop the process at once, so the process
//!   itself can write nothing. The keeper (`keeper.rs`) sees the window's
//!   exit code and writes the entry for it.
//!
//! Each entry also leaves a small marker file, so the next window can say
//! once that there is something to read ([`take_news`]).
//!
//! What an entry holds: the time, the version and build, which process and
//! thread, the message and the place in the source, and the call stack as
//! far as the exe can name it. Nothing is read from the game, Steam or the
//! network for it, and nothing is sent anywhere: the file stays on this PC
//! until the user passes it on.

use std::backtrace::Backtrace;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The log, in the data folder.
pub const FILE: &str = "crash.log";
/// The log before it was started anew ([`MAX_BYTES`]).
const OLD: &str = "crash.log.old";
/// The marker: an entry was written that no window has told of yet.
const NEWS: &str = "crash.new";
/// A log larger than this is set aside as [`OLD`] before the next entry.
const MAX_BYTES: u64 = 512 * 1024;
/// The call stack's lines kept in an entry.
const MAX_TRACE_LINES: usize = 120;

/// Write every panic of this process to the log from now on. `role` says
/// which process this is ("window" or "keeper"). Call it once, first
/// thing.
pub fn install(role: &'static str) {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let place = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
        let body = panic_body(
            thread.name().unwrap_or("unnamed"),
            place.as_deref(),
            &message(info.payload()),
            &Backtrace::force_capture().to_string(),
        );
        write(
            crate::paths::data_dir(),
            &entry(SystemTime::now(), role, &body),
        );
        before(info);
    }));
}

/// Write down an error that ended the process without a panic.
pub fn error(role: &'static str, text: &str) {
    let body = format!("stopped with an error:\n{}\n", text.trim_end());
    write(
        crate::paths::data_dir(),
        &entry(SystemTime::now(), role, &body),
    );
}

/// In the keeper: the window ended with this exit code. Written down only
/// when the code is one Windows gives a process it had to stop (a panic
/// and a returned error are written by the window itself, and a window
/// closed by the user or by Steam's "Stop" is no crash).
pub fn ended(code: i32) {
    if let Some(body) = ended_body(code) {
        write(
            crate::paths::data_dir(),
            &entry(SystemTime::now(), "keeper", &body),
        );
    }
}

/// Whether an entry was written since a window last asked; asking forgets
/// it. `dir` is the data folder.
pub fn take_news(dir: &Path) -> bool {
    let marker = dir.join(NEWS);
    marker.is_file() && fs::remove_file(marker).is_ok()
}

/// The text a panic carries: almost always a string.
fn message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "(no message)".to_string()
    }
}

/// A panic's part of an entry.
fn panic_body(thread: &str, place: Option<&str>, message: &str, trace: &str) -> String {
    let mut out = format!("panic on thread \"{thread}\"");
    if let Some(place) = place {
        out.push_str(&format!(" at {place}"));
    }
    out.push_str(&format!(":\n{}\n", message.trim_end()));
    let lines: Vec<&str> = trace.lines().collect();
    if !lines.is_empty() {
        out.push_str("call stack:\n");
        for line in lines.iter().take(MAX_TRACE_LINES) {
            out.push_str(line);
            out.push('\n');
        }
        if lines.len() > MAX_TRACE_LINES {
            out.push_str(&format!(
                "(… {} more lines)\n",
                lines.len() - MAX_TRACE_LINES
            ));
        }
    }
    out
}

/// The entry for a window that ended with `code`, when that is a code
/// Windows gives a process it stopped: these have the two highest bits set
/// (0xC000_0000 and up), which no code of ds3sm's own has.
pub(super) fn ended_body(code: i32) -> Option<String> {
    let code = code as u32;
    if code < 0xC000_0000 {
        return None;
    }
    let name = match code {
        0xC000_0005 => "access violation",
        0xC000_001D => "illegal instruction",
        0xC000_00FD => "stack overflow",
        0xC000_0135 => "a DLL was not found",
        0xC000_0139 => "a DLL lacks a function the program needs",
        0xC000_0142 => "a DLL failed to start",
        0xC000_0374 => "heap corruption",
        0xC000_0409 => "the program stopped itself (fail-fast)",
        0xC000_013A => return None, // Ctrl+C
        _ => "not a code ds3sm knows",
    };
    Some(format!(
        "the window was ended by Windows with code {code:#010X} ({name}).\n\
         The window itself could write nothing; an entry just above, if there \
         is one from the same moment, belongs to it.\n"
    ))
}

/// One entry: a headline with the time, the build, then the body.
fn entry(when: SystemTime, role: &str, body: &str) -> String {
    let secs = when
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i128);
    let day = secs.rem_euclid(86_400);
    let windows =
        crate::borderless::windows_build().map_or_else(|| "unknown".to_string(), |b| b.to_string());
    format!(
        "==== {} {:02}:{:02}:{:02} UTC ====\n\
         ds3sm {} ({}, {}), {role} process {}, Windows build {windows}\n\
         {}\n",
        crate::history::date(secs * 1_000_000_000),
        day / 3600,
        day / 60 % 60,
        day % 60,
        crate::version::label(),
        crate::version::tier(),
        crate::version::reach(),
        std::process::id(),
        body.trim_end(),
    )
}

/// Add an entry to the log in `dir` and leave the marker. Every failure is
/// passed over: this runs while the program is already failing, and must
/// never fail it a second time.
fn write(dir: &Path, entry: &str) {
    let log = dir.join(FILE);
    if fs::metadata(&log).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = fs::rename(&log, dir.join(OLD));
    }
    let new = !log.exists();
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&log) else {
        return;
    };
    if new {
        let _ = file.write_all(
            b"ds3sm crash log. Written only on this PC; nothing is sent anywhere.\n\
              If you pass it on with a report, read it first.\n\n",
        );
    }
    let _ = file.write_all(entry.as_bytes());
    let _ = file.write_all(b"\n");
    let _ = fs::write(dir.join(NEWS), b"");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// An empty folder of this test's own, under the system's temporary
    /// folder.
    fn folder(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ds3sm-crashlog-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_entry_says_when_what_and_where() {
        // 2026-12-17 04:05:06 UTC.
        let when = UNIX_EPOCH + Duration::from_secs(1_797_480_306);
        let body = panic_body(
            "monitor",
            Some("src/x.rs:10:5"),
            "index out of bounds\n",
            "0: first\n1: second\n",
        );
        let text = entry(when, "window", &body);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("==== 2026-12-17 04:05:06 UTC ===="));
        let second = lines.next().unwrap();
        let build = format!(
            "ds3sm {} ({}, {}), ",
            crate::version::label(),
            crate::version::tier(),
            crate::version::reach()
        );
        assert!(second.starts_with(&build), "{second}");
        assert!(second.contains("window process"));
        assert_eq!(
            lines.next(),
            Some("panic on thread \"monitor\" at src/x.rs:10:5:")
        );
        assert_eq!(lines.next(), Some("index out of bounds"));
        assert_eq!(lines.next(), Some("call stack:"));
        assert_eq!(lines.next(), Some("0: first"));
        assert_eq!(lines.next(), Some("1: second"));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn a_long_call_stack_is_cut() {
        let trace: String = (0..MAX_TRACE_LINES + 7)
            .map(|i| format!("{i}: frame\n"))
            .collect();
        let body = panic_body("main", None, "x", &trace);
        assert!(body.starts_with("panic on thread \"main\":\nx\n"));
        assert!(body.contains(&format!("{}: frame\n", MAX_TRACE_LINES - 1)));
        assert!(!body.contains(&format!("{MAX_TRACE_LINES}: frame\n")));
        assert!(body.ends_with("(… 7 more lines)\n"));
    }

    #[test]
    fn a_panic_message_is_read_from_either_kind_of_string() {
        assert_eq!(message(&"plain"), "plain");
        assert_eq!(message(&String::from("owned")), "owned");
        assert_eq!(message(&7u8), "(no message)");
    }

    #[test]
    fn only_codes_windows_stops_a_process_with_are_written() {
        // The window's own ends: closed, an error, a panic, the keeper's
        // requests, and Ctrl+C in a console.
        for code in [0, 1, 101, 0x4453_0001, 0x4453_0003, 0xC000_013Au32 as i32] {
            assert_eq!(ended_body(code), None, "{code:#X}");
        }
        let violation = ended_body(0xC000_0005u32 as i32).unwrap();
        assert!(violation.contains("0xC0000005 (access violation)"));
        let unknown = ended_body(0xC0FF_EE00u32 as i32).unwrap();
        assert!(unknown.contains("0xC0FFEE00 (not a code ds3sm knows)"));
    }

    #[test]
    fn entries_add_up_and_the_news_is_told_once() {
        let dir = folder("adds");
        assert!(!take_news(&dir));
        write(&dir, "first\n");
        write(&dir, "second\n");
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        // The opening lines once, then both entries in order.
        assert_eq!(text.matches("ds3sm crash log.").count(), 1);
        assert!(text.find("first").unwrap() < text.find("second").unwrap());
        assert!(take_news(&dir));
        assert!(!take_news(&dir));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_large_log_is_set_aside() {
        let dir = folder("large");
        fs::write(dir.join(FILE), vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        write(&dir, "fresh\n");
        assert_eq!(fs::metadata(dir.join(OLD)).unwrap().len(), MAX_BYTES + 1);
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.starts_with("ds3sm crash log.") && text.contains("fresh"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_passed_over() {
        let dir = folder("gone");
        fs::remove_dir_all(&dir).unwrap();
        write(&dir, "lost\n");
        assert!(!take_news(&dir));
    }
}
