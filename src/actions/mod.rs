//! `ds3sm-cli act`: features that write to the game's memory or call a game
//! function (`actions` feature).
//!
//! # Rules every action follows
//!
//! - **Name.** The full build is `ds3sm.exe` (the window) and
//!   `ds3sm-cli.exe`; a build without this module is read-only towards
//!   the game. Every `act` command first prints the build kind, and
//!   [`run`] refuses every action when the executable's name says
//!   read-only (see [`name_allows_actions`]).
//! - **Token.** Passing the name check gives a [`Guarded`] token
//!   ([`guarded`]); every action function takes that token as a parameter,
//!   so none can be called without the check. There is no account check:
//!   the actions run on whichever account is signed in to Steam.
//! - **Footprint.** Writes go through `procwrite::Writer`, opened for one
//!   action and dropped right after; a game function is called through
//!   `proccall::Target::call_once`, which writes nothing.
//! - **Log.** Every attempt is appended to `runs/actions-log.tsv` with
//!   [`log`], a local record. No Steam IDs, names or addresses go in it.
//!
//! # Adding an action
//!
//! One submodule beside this file (taking `&Guarded`, calling [`log`]), one
//! [`ActCmd`] variant and one arm in [`run`].
//!
//! # In the monitor
//!
//! The monitor uses two actions on its own
//! (`monitor/hooks_actions.rs`): the block-list refresh when Steam's block
//! list changes (or at `Command::RefreshBlockList`), and the game's leave
//! for `Command::Leave`. The name check runs once at the monitor's start
//! ([`for_monitor`]); the two switches in the optional settings file
//! `ds3sm-actions.toml` next to the executable ([`Switches`],
//! [`monitor_switches`]) can turn either off, and are read again at each
//! settings reload. The file is separate from `ds3sm.toml` on purpose: that
//! one is rewritten by `config::save`.
//!
//! For the window (`gui` feature): `save_switches` writes the file,
//! `switches_now` reads it with no monitor running, `read_log` gives the
//! newest lines of the action log.

pub(crate) mod block_refresh;
pub(crate) mod leave;

use crate::game::Game;
use crate::paths;
use crate::procwrite::Writer;
use crate::win;
use anyhow::{Context, Result, bail};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The optional settings file holding the monitor's switches, next to the
/// executable.
const SETTINGS_FILE: &str = "ds3sm-actions.toml";
/// The action log, in `runs/` of the data folder.
const LOG_FILE: &str = "actions-log.tsv";

/// `ds3sm-cli act` subcommands.
#[derive(clap::Subcommand, Clone, Debug)]
pub enum ActCmd {
    /// Show whether actions could run now: the executable's name, the
    /// monitor's switches, the game, the block list as the game holds it (count only), the leave
    /// function's address, the loading-screen state, a test write handle
    /// (nothing is written) and the action log.
    Status,
    /// Make the game re-read the Steam block list now instead of within 5
    /// minutes: sets the game's block-list timer to 1 s below its period
    /// (a 4-byte write, repeated at most twice if the game overwrites it),
    /// then watches up to 5 s for the game's refresh.
    BlockRefresh,
    /// Leave the current multiplayer session (as host or client) by
    /// starting the game's own leave function once on a new thread; nothing
    /// is written to the game. Then watches up to 15 s for the session to
    /// end. The firewall-based `ds3sm-cli leave` remains the way to leave
    /// without game access.
    Leave,
}

pub fn run(cmd: ActCmd) -> Result<()> {
    println!("ds3sm-cli {}", crate::VERSION);
    let stem = exe_stem();
    // Checked here, before the match, so a new action can't skip it.
    let token = guarded(&stem);
    match (cmd, token) {
        (ActCmd::Status, token) => status(&stem, token.ok().as_ref()),
        (_, Err(why)) => bail!(why),
        (ActCmd::BlockRefresh, Ok(g)) => block_refresh::run(&g),
        (ActCmd::Leave, Ok(g)) => leave::run(&g),
    }
}

// ---------------------------------------------------------------------------
// Executable name
// ---------------------------------------------------------------------------

/// What the read-only variant's file names contain (`ds3sm-readonly.exe`,
/// `ds3sm-readonly-cli.exe`), compared without case, `-`, `_` or spaces.
const READ_ONLY_MARK: &str = "readonly";
/// The refusal when this build carries a read-only name.
const WRONG_NAME: &str = "this build can write to the game but its file name says read-only, so actions are refused; give the file back its original name";
/// The refusal when the executable's name can't be read.
const UNKNOWN_NAME: &str = "the executable's name could not be read, so actions are refused";

/// Why [`name_allows_actions`] refused `stem`.
fn name_refusal(stem: &str) -> &'static str {
    if stem.is_empty() {
        UNKNOWN_NAME
    } else {
        WRONG_NAME
    }
}

/// Whether an executable with file stem `stem` may run actions: any name
/// that doesn't say read-only (`readonly`, `read-only`, `read_only`, `read
/// only`, any case). A write-capable exe under such a name could be run,
/// copied or shared as the read-only tool. An empty stem (Windows couldn't
/// say) is refused too: fail closed.
fn name_allows_actions(stem: &str) -> bool {
    let plain: String = stem
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .flat_map(char::to_lowercase)
        .collect();
    !plain.is_empty() && !plain.contains(READ_ONLY_MARK)
}

/// The running executable's file stem; empty if Windows can't say.
fn exe_stem() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The token
// ---------------------------------------------------------------------------

/// Proof that the executable's name allows actions. Zero-size; only this
/// module (and its submodules) can make one.
pub struct Guarded(());

/// The token for an executable with file stem `stem`, or why not.
fn guarded(stem: &str) -> Result<Guarded, &'static str> {
    if name_allows_actions(stem) {
        Ok(Guarded(()))
    } else {
        Err(name_refusal(stem))
    }
}

/// `ds3sm-actions.toml` next to the running executable.
fn settings_path() -> PathBuf {
    paths::exe_dir().join(SETTINGS_FILE)
}

/// The check every `act` command makes (the executable's name), made once
/// when the monitor starts. The error is one line for the monitor's start
/// line.
pub fn for_monitor() -> Result<Guarded, String> {
    guarded(&exe_stem()).map_err(String::from)
}

/// The monitor's switches from the settings file as it is now: at start
/// and again at each settings reload. Takes the token so the name check
/// comes first; it is not made again.
pub fn monitor_switches(_: &Guarded) -> Result<Switches, String> {
    switches(&settings_path())
}

/// The switches as a monitor started now would read them, for a window
/// with no monitor running: the name check first, then the file, with the
/// same rules as [`for_monitor`] and [`monitor_switches`].
#[cfg(feature = "gui")]
pub fn switches_now() -> Result<Switches, String> {
    let token = for_monitor()?;
    monitor_switches(&token)
}

/// A token for tests elsewhere in the crate (the monitor hook's own).
#[cfg(test)]
pub(crate) fn test_token() -> Guarded {
    Guarded(())
}

// ---------------------------------------------------------------------------
// The monitor's switches
// ---------------------------------------------------------------------------

/// The key turning the monitor's automatic block-list refresh on or off.
const AUTO_REFRESH: &str = "auto_refresh";
/// The key turning the monitor's in-game leave on or off.
const GAME_LEAVE: &str = "game_leave";

/// What the full build's monitor may do on its own, from
/// `ds3sm-actions.toml` (both on unless set to `false`; with no file,
/// both on). `act` commands
/// ignore them: those are run by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switches {
    /// Refresh the game's block list when Steam's changes.
    pub auto_refresh: bool,
    /// `Command::Leave` calls the game's leave function.
    pub game_leave: bool,
}

/// What is said when the settings file can't be used. The parser's message
/// is not shown: it can quote a line of the file.
const BAD_SETTINGS: &str = "ds3sm-actions.toml can't be read or isn't valid TOML";

/// The switches from the settings file at `path`; both on when there is no
/// file.
fn switches(path: &Path) -> Result<Switches, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_switches(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => parse_switches(""),
        Err(_) => Err(BAD_SETTINGS.into()),
    }
}

/// The switches from the settings text. A missing key is on; unknown keys
/// are ignored; a key that is not `true` or `false` refuses, so a typo like
/// `auto_refresh = "no"` never leaves a feature on by default.
fn parse_switches(text: &str) -> Result<Switches, String> {
    let table: toml::Table = toml::from_str(text).map_err(|_| BAD_SETTINGS.to_string())?;
    let flag = |key: &str| match table.get(key) {
        None => Ok(true),
        Some(toml::Value::Boolean(b)) => Ok(*b),
        Some(_) => Err(format!(
            "`{key}` in ds3sm-actions.toml must be true or false"
        )),
    };
    Ok(Switches {
        auto_refresh: flag(AUTO_REFRESH)?,
        game_leave: flag(GAME_LEAVE)?,
    })
}

/// The settings file's text for `s`: a one-line header and the two keys.
#[cfg(any(feature = "gui", test))]
fn switches_text(s: Switches) -> String {
    format!(
        "# What the ds3sm monitor may do in the game on its own (true or false).\n\
         {AUTO_REFRESH} = {}\n{GAME_LEAVE} = {}\n",
        s.auto_refresh, s.game_leave
    )
}

/// Write the switches to `ds3sm-actions.toml` next to the executable,
/// creating it if missing. Atomic: a temporary file in the same folder,
/// then renamed over the old one, so a reader never sees half a file. Other
/// keys in an old file are not kept. A running monitor follows the file at
/// its next settings reload.
#[cfg(feature = "gui")]
pub fn save_switches(s: Switches) -> Result<(), String> {
    let path = settings_path();
    let tmp = path.with_extension("toml.tmp");
    let done = std::fs::write(&tmp, switches_text(s)).and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("couldn't write {SETTINGS_FILE} ({e})"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Action log
// ---------------------------------------------------------------------------

/// `runs/actions-log.tsv` in the data folder.
fn log_path() -> PathBuf {
    paths::runs_dir().join(LOG_FILE)
}

/// Append one action attempt to the log. A failure only prints a warning:
/// the log never fails the action.
pub fn log(action: &str, outcome: &str) {
    let path = log_path();
    let unix_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Err(e) = append(&path, &log_line(unix_s, action, outcome)) {
        eprintln!(
            "warning: couldn't write the action log {} ({e:#})",
            path.display()
        );
    }
}

fn append(path: &Path, line: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .with_context(|| format!("appending to {}", path.display()))
}

/// One log line: `unix_time_s<TAB>action<TAB>outcome<LF>`. Tabs and line
/// breaks inside a field become spaces, so every line has three fields.
fn log_line(unix_s: u64, action: &str, outcome: &str) -> String {
    let field = |s: &str| s.replace(['\t', '\r', '\n'], " ");
    format!("{unix_s}\t{}\t{}\n", field(action), field(outcome))
}

/// How much of the end of the log [`read_log`] reads at most.
#[cfg(feature = "gui")]
const LOG_TAIL: u64 = 64 * 1024;

/// One line of the action log.
#[cfg(any(feature = "gui", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub unix_s: u64,
    pub action: String,
    pub outcome: String,
}

/// One log line back into its fields; `None` for a line with fewer than
/// three fields or a time that is not a number. Extra tabs (a line edited
/// by hand) stay in the outcome, as spaces.
#[cfg(any(feature = "gui", test))]
fn parse_line(line: &str) -> Option<LogEntry> {
    let mut f = line.trim_end_matches(['\r', '\n']).splitn(3, '\t');
    let unix_s = f.next()?.trim().parse().ok()?;
    let action = f.next()?.to_string();
    let outcome = f.next()?.replace('\t', " ");
    Some(LogEntry {
        unix_s,
        action,
        outcome,
    })
}

/// The newest `max` lines of the action log, newest first; empty when the
/// log is missing or can't be read. Only the last [`LOG_TAIL`] bytes are
/// read, so a long log costs no more than a short one.
#[cfg(feature = "gui")]
pub fn read_log(max: usize) -> Vec<LogEntry> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let read = || -> std::io::Result<String> {
        let mut f = std::fs::File::open(log_path())?;
        let len = f.metadata()?.len();
        let from = len.saturating_sub(LOG_TAIL);
        f.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        f.take(LOG_TAIL).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // Started inside a line: drop that part.
        Ok(match (from > 0, text.find('\n')) {
            (true, Some(i)) => text[i + 1..].to_string(),
            (true, None) => String::new(),
            (false, _) => text,
        })
    };
    let Ok(text) = read() else {
        return Vec::new();
    };
    text.lines()
        .rev()
        .filter_map(parse_line)
        .take(max)
        .collect()
}

// ---------------------------------------------------------------------------
// act status
// ---------------------------------------------------------------------------

/// `ds3sm-cli act status`. Writes nothing to the game and is not logged.
/// `stem` is the executable's file stem, `token` the proof that actions may
/// run under it (`None`: refused).
fn status(stem: &str, token: Option<&Guarded>) -> Result<()> {
    if token.is_some() {
        println!("executable name: {stem}: ok");
    } else {
        println!(
            "executable name: {stem}: actions refused: {}",
            name_refusal(stem)
        );
    }
    let settings = settings_path();
    println!(
        "settings file: {}{}",
        settings.display(),
        if settings.exists() {
            ""
        } else {
            " (none: defaults)"
        }
    );
    match switches(&settings) {
        Ok(s) => println!(
            "monitor switches: {AUTO_REFRESH} = {}, {GAME_LEAVE} = {}",
            s.auto_refresh, s.game_leave
        ),
        Err(e) => println!("monitor switches: not read: {e}"),
    }

    let pid = win::find_process(win::DS3_EXE);
    match pid {
        Some(pid) => println!("game: running (PID {pid})"),
        None => println!("game: not running"),
    }
    if pid.is_some() {
        // The same read-only read `ds3sm-cli game` does; counts only, no IDs.
        match Game::attach() {
            Ok(game) => {
                match game.block_list() {
                    Some(b) => println!(
                        "block list in game: {} account(s), next refresh in {:.0} s",
                        b.ids.len(),
                        b.refresh_in_s()
                    ),
                    None => println!("block list in game: not found"),
                }
                // Module-relative, so it compares across game starts.
                match game.leave_function() {
                    Ok(f) => println!(
                        "leave function: {}+{:#X} ({} call site(s) agree)",
                        win::DS3_EXE,
                        f.rva,
                        f.sites
                    ),
                    // "leave function not found: <check>".
                    Err(e) => println!("{e}"),
                }
                println!(
                    "loading screen: {}",
                    match game.loading() {
                        Some(true) => "yes",
                        Some(false) => "no",
                        None => "unknown",
                    }
                );
            }
            Err(e) => println!("block list in game: not read ({e:#})"),
        }
    }
    // No write handle under a refused name: `status` is the one command
    // that runs there, and it must not open one either.
    match (token, pid) {
        (None, _) => println!("write handle: not tried (executable name refused)"),
        (Some(g), Some(pid)) => match test_write_handle(g, pid) {
            Ok(()) => println!("write handle: opened and closed (nothing written)"),
            Err(e) => println!("write handle: failed: {e:#}"),
        },
        (Some(_), None) => println!("write handle: not tried (game not running)"),
    }

    let log = log_path();
    match std::fs::read_to_string(&log) {
        Ok(text) => println!(
            "action log: {}: {} line(s)",
            log.display(),
            text.lines().count()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("action log: {}: none yet", log.display())
        }
        Err(e) => println!("action log: {}: can't be read ({e})", log.display()),
    }
    Ok(())
}

/// Open a write handle to `pid` and drop it at once, writing nothing.
fn test_write_handle(_: &Guarded, pid: u32) -> Result<()> {
    Writer::open(pid).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_settings_file_means_both_switches_on() {
        let p = std::env::temp_dir().join(format!("ds3sm-no-such-{}.toml", std::process::id()));
        assert_eq!(
            switches(&p),
            Ok(Switches {
                auto_refresh: true,
                game_leave: true,
            })
        );
    }

    #[test]
    fn switches_default_on_and_ignore_other_keys() {
        let on = Switches {
            auto_refresh: true,
            game_leave: true,
        };
        assert_eq!(parse_switches("account = 76561198000000001"), Ok(on));
        assert_eq!(parse_switches(""), Ok(on));
        assert_eq!(
            parse_switches("account = 1\nauto_refresh = false\nother = \"x\"\n"),
            Ok(Switches {
                auto_refresh: false,
                game_leave: true,
            })
        );
        assert_eq!(
            parse_switches("game_leave = false\nauto_refresh = true"),
            Ok(Switches {
                auto_refresh: true,
                game_leave: false,
            })
        );
    }

    #[test]
    fn a_switch_of_the_wrong_type_refuses() {
        for (text, key) in [
            ("auto_refresh = \"no\"", "auto_refresh"),
            ("auto_refresh = 0", "auto_refresh"),
            ("game_leave = \"false\"", "game_leave"),
            ("game_leave = [true]", "game_leave"),
        ] {
            let e = parse_switches(text).unwrap_err();
            assert!(e.starts_with(&format!("`{key}`")), "{text}: {e}");
            assert!(!e.contains('\n'));
        }
        assert_eq!(
            parse_switches("auto_refresh = = true"),
            Err(BAD_SETTINGS.to_string())
        );
        // No digit run long enough to be (part of) an ID, and one line.
        assert!(!BAD_SETTINGS.contains('\n'));
    }

    #[test]
    fn only_a_read_only_name_is_refused() {
        for stem in [
            "ds3sm-readonly",
            "ds3sm-readonly-cli",
            "DS3SM-ReadOnly",
            "ds3sm-read-only",
            "ds3sm_read_only-cli",
            "ds3sm read only",
            "readonly",
        ] {
            assert!(!name_allows_actions(stem), "{stem}");
        }
        for stem in ["ds3sm", "ds3sm-cli", "DS3SM", "ds3sm2", "ds3sm.old"] {
            assert!(name_allows_actions(stem), "{stem}");
        }
        // Nothing but separators counts as unknown.
        assert!(!name_allows_actions("-_ "));
        // The name unknown: refused (fail closed), and said so.
        assert!(!name_allows_actions(""));
        assert_eq!(name_refusal(""), UNKNOWN_NAME);
        assert_eq!(name_refusal("ds3sm-readonly"), WRONG_NAME);
        assert!(guarded("ds3sm").is_ok());
        assert_eq!(guarded("ds3sm-readonly").err(), Some(WRONG_NAME));
        assert_eq!(guarded("").err(), Some(UNKNOWN_NAME));
        assert!(!WRONG_NAME.contains('\n'));
    }

    #[test]
    fn version_names_the_full_build() {
        use clap::CommandFactory;
        assert_eq!(
            crate::Cli::command().render_version(),
            format!(
                "ds3sm-cli {} (can write to the game)\n",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn the_written_switches_read_back_the_same() {
        for auto_refresh in [false, true] {
            for game_leave in [false, true] {
                let s = Switches {
                    auto_refresh,
                    game_leave,
                };
                let text = switches_text(s);
                assert_eq!(parse_switches(&text), Ok(s), "{text}");
                assert!(text.starts_with('#'));
                assert_eq!(text.lines().filter(|l| l.starts_with('#')).count(), 1);
            }
        }
    }

    #[test]
    fn log_lines_parse_back() {
        assert_eq!(
            parse_line("1765400000\tblock-refresh\tauto: written\r\n"),
            Some(LogEntry {
                unix_s: 1765400000,
                action: "block-refresh".into(),
                outcome: "auto: written".into(),
            })
        );
        // What `log_line` writes comes back as it went in.
        let line = log_line(7, "leave", "monitor: not left: not in a session");
        let e = parse_line(&line).unwrap();
        assert_eq!(
            (e.unix_s, e.action.as_str(), e.outcome.as_str()),
            (7, "leave", "monitor: not left: not in a session")
        );
        // An empty outcome is still three fields.
        assert_eq!(parse_line("5\tleave\t").unwrap().outcome, "");
        // Short lines.
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("5"), None);
        assert_eq!(parse_line("5\tleave"), None);
        // A time that is not a number.
        assert_eq!(parse_line("soon\tleave\tok"), None);
        assert_eq!(parse_line("-5\tleave\tok"), None);
        assert_eq!(parse_line("1.5\tleave\tok"), None);
        // Extra tabs stay in the outcome.
        assert_eq!(
            parse_line("5\tleave\tone\ttwo\tthree").unwrap().outcome,
            "one two three"
        );
    }

    #[test]
    fn log_line_has_three_fields() {
        assert_eq!(
            log_line(1765400000, "block-refresh", "ok"),
            "1765400000\tblock-refresh\tok\n"
        );
        assert_eq!(
            log_line(5, "a\tb", "line one\r\nline two"),
            "5\ta b\tline one  line two\n"
        );
    }
}
