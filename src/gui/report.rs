//! The problem report: one zip file a user can keep with notes on a
//! problem, made by Settings › Data › "Export report".
//!
//! The zip (`reports/report-<YYYY-MM-DD-HHMMSS>.zip` in the data folder)
//! holds:
//!
//! - `report.txt`: the build label and kind, the Windows build, whether
//!   ds3sm has administrator rights, where the data folder and settings
//!   file are (relative to the program's folder, never a full path: it
//!   would name the Windows user), the settings file's text and the
//!   summary of the newest run with players (player names and Steam IDs
//!   included);
//! - `ds3sm.toml`, the settings file, when there is one. Both copies of the
//!   settings leave the home location out ([`without_home`]);
//! - `crash.log` (and `crash.log.old`) when there is one;
//! - with the actions, `ds3sm-actions.toml` and `runs/actions-log.tsv`
//!   when there are;
//! - under `runs/` the newest run with players and the newest run file
//!   (often an empty one made when the monitor started again), or with
//!   "last 7 days" also every run file of the last 7 days
//!   ([`chosen_runs`]).
//!
//! A run file may be open in the running monitor (SQLite's WAL mode: part
//! of its data still sits in the `-wal` file beside it), so it is never
//! copied as bytes: SQLite itself writes a consistent copy of it
//! (`VACUUM INTO`) to a temporary file, which goes into the zip and is
//! then deleted.
//!
//! The zip container is written here ([`Zip`]): local headers, the central
//! directory, CRC-32 and deflate (`miniz_oxide`). No zip64: a file of
//! 4 GiB or more is left out, and said so.
//!
//! Everything runs on a helper thread ([`Export`]); the window shows the
//! result as a toast.

use super::detail::Action;
use super::localtime::{Civil, local};
use super::parts::Tone;
use super::toasts::Toast;
use rusqlite::{Connection, OpenFlags};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The reports' folder, in the data folder.
pub const FOLDER: &str = "reports";
/// How far back "With last 7 days" reaches.
const WEEK: Duration = Duration::from_secs(7 * 86_400);
/// The largest file and the largest zip a zip without zip64 can hold.
const ZIP_LIMIT: u64 = u32::MAX as u64;
/// Why a file that large is left out.
const TOO_BIG: &str = "4 GiB or larger";
/// Deflate level (miniz's default).
const LEVEL: u8 = 6;
/// The actions' switches file, next to the settings file, and their log,
/// in `runs/` (`actions/mod.rs`).
#[cfg(feature = "actions")]
const ACTION_SWITCHES: &str = "ds3sm-actions.toml";
#[cfg(feature = "actions")]
const ACTION_LOG: &str = "actions-log.tsv";

// ---------------------------------------------------------------------------
// The helper thread
// ---------------------------------------------------------------------------

/// A finished report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    pub path: PathBuf,
    pub bytes: u64,
    /// How many run files it holds.
    pub runs: usize,
    /// What could not go in, and why, one short line each.
    pub left_out: Vec<String>,
}

/// The report being made, while it is.
#[derive(Debug, Default)]
pub struct Export {
    rx: Option<Receiver<Result<Made, String>>>,
}

impl Export {
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// Start making a report on a helper thread; does nothing while one is
    /// being made. `week`: every run of the last 7 days, not only the
    /// latest.
    pub fn start(
        &mut self,
        ctx: &eframe::egui::Context,
        data_dir: PathBuf,
        settings_file: PathBuf,
        week: bool,
    ) -> Result<(), String> {
        if self.busy() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("report".into())
            .spawn(move || {
                let _ = tx.send(make(&data_dir, &settings_file, week, SystemTime::now()));
                ctx.request_repaint();
            })
            .map_err(|e| format!("The report could not be started: {e}"))?;
        self.rx = Some(rx);
        Ok(())
    }

    /// The result, once the thread has finished.
    pub fn poll(&mut self) -> Option<Result<Made, String>> {
        let rx = self.rx.as_ref()?;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The report stopped before it was finished.".into())
            }
        };
        self.rx = None;
        Some(result)
    }
}

/// The toast for a result.
pub fn toast(result: &Result<Made, String>) -> Toast {
    match result {
        Ok(made) => {
            let name = made
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut text = format!(
                "Saved {name} ({}, {}) in the reports folder.",
                size(made.bytes),
                runs_text(made.runs)
            );
            for line in &made.left_out {
                text.push_str(&format!(" Left out: {line}."));
            }
            let tone = if made.left_out.is_empty() {
                Tone::Neutral
            } else {
                Tone::Warn
            };
            Toast::new(tone, text).with("Open folder", Some(Action::OpenReports))
        }
        Err(why) => Toast::new(Tone::Warn, why.clone()),
    }
}

/// Open the reports' folder (made first if missing) in Windows Explorer.
pub fn open_folder(data_dir: &Path) -> anyhow::Result<()> {
    let folder = data_dir.join(FOLDER);
    std::fs::create_dir_all(&folder)?;
    crate::win::open_folder(&std::path::absolute(&folder)?)
}

fn runs_text(n: usize) -> String {
    match n {
        0 => "no run file".into(),
        1 => "1 run file".into(),
        n => format!("{n} run files"),
    }
}

/// A size for people: KB, MB or GB with one decimal.
fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b < 1e6 {
        format!("{:.0} KB", (b / 1e3).max(1.0))
    } else if b < 1e9 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.1} GB", b / 1e9)
    }
}

// ---------------------------------------------------------------------------
// Making the report
// ---------------------------------------------------------------------------

/// The run files in `runs_dir`: `(name, start)`, newest first.
fn run_files(runs_dir: &Path) -> Vec<(String, u64)> {
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut runs: Vec<(String, u64)> = entries
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type().ok()?.is_file().then_some(())?;
            let name = e.file_name().into_string().ok()?;
            let start = super::data::run_start(&name)?;
            Some((name, start))
        })
        .collect();
    runs.sort_by_key(|a| std::cmp::Reverse(a.1));
    runs
}

/// Whether the run file at `path` names at least one player (a `peer`
/// row). Opened read-only, as [`snapshot`] opens it, so a run the monitor
/// is writing can be asked; a file that can't be read counts as none.
fn has_players(path: &Path) -> bool {
    (|| -> rusqlite::Result<bool> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(1))?;
        db.query_row("SELECT EXISTS (SELECT 1 FROM peer)", [], |r| r.get(0))
    })()
    .unwrap_or(false)
}

/// How many of the newest run files [`chosen_runs`] opens to find one
/// with players: enough to pass the empty waiting runs of an evening, few
/// enough that a folder of hundreds of runs is not read through.
const PLAYED_LOOKBACK: usize = 20;

/// The run files a report holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Chosen {
    /// `(name, start)`, newest first.
    runs: Vec<(String, u64)>,
    /// The newest run with players, whose summary goes into `report.txt`;
    /// `None`: none among the newest [`PLAYED_LOOKBACK`].
    played: Option<String>,
}

/// The run files to include: the newest run with players, and the newest
/// run file when that is another one (each start of the monitor makes a
/// file at once, and the window starts one again when the game closes, so
/// the newest is often an empty waiting run; it has no players, so it is
/// small, and it shows the state at export time). With `week`, also every
/// run started within 7 days of `now`.
fn chosen_runs(runs_dir: &Path, week: bool, now: SystemTime) -> Chosen {
    let all = run_files(runs_dir);
    let played = all
        .iter()
        .take(PLAYED_LOOKBACK)
        .position(|(name, _)| has_players(&runs_dir.join(name)));
    let since = now
        .checked_sub(WEEK)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let runs = all
        .iter()
        .enumerate()
        .filter(|(i, (_, start))| *i == 0 || Some(*i) == played || (week && *start >= since))
        .map(|(_, run)| run.clone())
        .collect();
    Chosen {
        runs,
        played: played.map(|i| all[i].0.clone()),
    }
}

/// Where `p` is, as the report says it. Never a full path: that would name
/// the Windows user (`C:\Users\<name>\…`). Inside the program's folder
/// `program`, the part after it; elsewhere, only that. Compared without
/// case, as Windows compares paths.
fn place(p: &Path, program: &Path) -> String {
    let full = |p: &Path| {
        let p = if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        };
        std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
    };
    let (p, program) = (full(p), full(program));
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    if !lower(&p).starts_with(lower(&program)) {
        return "outside the program's folder".into();
    }
    let rest: PathBuf = p.components().skip(program.components().count()).collect();
    if rest.as_os_str().is_empty() {
        "the program's folder".into()
    } else {
        format!("{} in the program's folder", rest.display())
    }
}

/// The settings file's text with the home location left out: the first
/// `home_lat` or `home_lon` line becomes [`HOME_LEFT_OUT`], any other is
/// dropped, every other line stays byte for byte. Done on the text, not
/// by parsing, so comments, order and a file that is not valid TOML stay
/// as they are. A key line anywhere counts (`config.rs` reads the two at
/// the top level), quoted keys included; the line's comment goes with it.
fn without_home(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut said = false;
    for line in text.split_inclusive('\n') {
        if !is_home_line(line) {
            out.push_str(line);
        } else if !said {
            said = true;
            out.push_str(HOME_LEFT_OUT);
            // Keep the line's own ending (`\r\n` or `\n`; none at the end).
            out.push_str(&line[line.trim_end_matches(['\r', '\n']).len()..]);
        }
    }
    out
}

/// What stands in the report's settings for a home location.
const HOME_LEFT_OUT: &str = "# home location: set, left out of the report";

/// Whether `line` sets `home_lat` or `home_lon`, also as a comment (`#
/// home_lat = …`: an old location kept by hand is still one).
fn is_home_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once('=') else {
        return false;
    };
    // A file saved with a byte-order mark still reads as settings.
    let key = key.trim_start_matches('\u{feff}');
    let key = key.trim().trim_start_matches('#').trim();
    let key = ['"', '\'']
        .iter()
        .find_map(|q| key.strip_prefix(*q).and_then(|k| k.strip_suffix(*q)))
        .unwrap_or(key)
        .trim();
    matches!(key, "home_lat" | "home_lon")
}

/// Whether a file of `len` bytes is too large for the zip; checked before
/// it is read.
fn too_big(len: u64) -> bool {
    len >= ZIP_LIMIT
}

/// A consistent copy of the run database `src`, made by SQLite (the
/// monitor may have it open), read into memory unless it is too large for
/// the zip. `tmp` is the temporary file, deleted again.
fn snapshot(src: &Path, tmp: &Path) -> Result<Vec<u8>, String> {
    let _ = std::fs::remove_file(tmp);
    let copied = (|| -> rusqlite::Result<()> {
        let db = Connection::open_with_flags(
            src,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
        Ok(())
    })();
    let read = copied
        .map_err(|e| e.to_string())
        .and_then(|()| match std::fs::metadata(tmp) {
            Ok(m) if too_big(m.len()) => Err(TOO_BIG.to_string()),
            _ => std::fs::read(tmp).map_err(|e| e.to_string()),
        });
    let _ = std::fs::remove_file(tmp);
    read
}

/// The summary of the run database in `bytes` (a copy made by
/// [`snapshot`]), read from the temporary file `tmp`.
fn summary_of(bytes: &[u8], tmp: &Path) -> String {
    let text = (|| -> Result<String, String> {
        std::fs::write(tmp, bytes).map_err(|e| e.to_string())?;
        let db = Connection::open_with_flags(tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| e.to_string())?;
        let rows = crate::summary::rows(&db).map_err(|e| format!("{e:#}"))?;
        let mut out = if rows.is_empty() {
            "No players in this run.\n".to_string()
        } else {
            crate::summary::render(&rows)
        };
        if let Ok(sided) = crate::summary::one_sided(&db) {
            for (name, d) in sided {
                out.push_str(&format!("one-sided path: {name} ({d})\n"));
            }
        }
        if let Some(note) = crate::summary::address_note(&db) {
            out.push_str(note);
            out.push('\n');
        }
        Ok(out)
    })();
    let _ = std::fs::remove_file(tmp);
    text.unwrap_or_else(|e| format!("The summary could not be read: {e}\n"))
}

/// What `report.txt` says.
#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
    /// When the report was made, local time.
    made: String,
    label: String,
    tier: String,
    reach: String,
    windows: Option<u32>,
    elevated: bool,
    /// Where the data folder and the settings file are ([`place`]).
    data_dir: String,
    settings_file: String,
    /// The settings file's text, home location left out (`None`: no file).
    settings: Option<String>,
    /// The run files in the zip, the latest first.
    runs: Vec<String>,
    /// The summarised run's file name, start (local time) and summary: the
    /// newest run with players, else the newest run.
    latest: Option<(String, String, String)>,
    /// That run has players ([`Chosen::played`]).
    played: bool,
}

/// A heading with a line under it.
fn heading(out: &mut String, text: &str) {
    out.push('\n');
    out.push_str(text);
    out.push('\n');
    out.push_str(&"-".repeat(text.chars().count()));
    out.push('\n');
}

fn report_text(f: &Facts) -> String {
    let mut out = String::from("ds3sm problem report\n\n");
    out.push_str(&format!("Made: {} (this PC's time)\n", f.made));
    out.push_str(&format!(
        "Build: ds3sm {} ({}, {})\n",
        f.label, f.tier, f.reach
    ));
    out.push_str(&format!(
        "Windows: {}\n",
        f.windows
            .map_or_else(|| "build unknown".to_string(), |b| format!("build {b}"))
    ));
    out.push_str(&format!(
        "Administrator rights: {}\n",
        if f.elevated { "yes" } else { "no" }
    ));
    out.push_str(&format!("Data folder: {}\n", f.data_dir));
    out.push_str(&format!("Settings file: {}\n", f.settings_file));
    if f.runs.is_empty() {
        out.push_str("Run files: none\n");
    } else {
        out.push_str(&format!("Run files: {}\n", f.runs.join(", ")));
    }
    heading(&mut out, "Settings");
    match &f.settings {
        Some(text) if !text.trim().is_empty() => {
            out.push_str(text.trim_end());
            out.push('\n');
        }
        Some(_) => out.push_str("The settings file is empty: every setting has its default.\n"),
        None => out.push_str("No settings file: every setting has its default.\n"),
    }
    match &f.latest {
        Some((name, start, summary)) => {
            let which = if f.played {
                "Latest run with players"
            } else {
                "Latest run"
            };
            heading(&mut out, &format!("{which}: {name}, started {start}"));
            out.push_str(summary.trim_end());
            out.push('\n');
        }
        None => {
            heading(&mut out, "Latest run");
            out.push_str("No run file in the runs folder.\n");
        }
    }
    out
}

/// A report's own unfinished files: its zip being written and the
/// temporary copy of a run (and SQLite's journal beside it).
fn leftover(name: &str) -> bool {
    name.starts_with("report-") && (name.ends_with(".zip.part") || name.contains(".tmp.sqlite"))
}

/// Delete what a report cut short (the window closed meanwhile) left in
/// the reports folder. Only one report is made at a time.
fn remove_leftovers(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_str().is_some_and(leftover) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A file to put in the zip as it is, when it exists: `(path, name in the
/// zip)`.
fn plain_file(zip: &mut Zip<std::fs::File>, path: &Path, name: &str, left_out: &mut Vec<String>) {
    match std::fs::metadata(path) {
        Ok(m) if too_big(m.len()) => left_out.push(format!("{name} ({TOO_BIG})")),
        Ok(_) => match std::fs::read(path) {
            Ok(bytes) => {
                if let Err(e) = zip.add(name, &bytes) {
                    left_out.push(format!("{name} ({e})"));
                }
            }
            Err(e) => left_out.push(format!("{name} ({e})")),
        },
        Err(_) => {}
    }
}

/// Make the report (see the module doc). Runs on the helper thread.
fn make(
    data_dir: &Path,
    settings_file: &Path,
    week: bool,
    now: SystemTime,
) -> Result<Made, String> {
    let fail = |e: &dyn std::fmt::Display| format!("The report could not be made: {e}");
    let folder = data_dir.join(FOLDER);
    std::fs::create_dir_all(&folder).map_err(|e| fail(&e))?;
    remove_leftovers(&folder);
    let unix = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let at = local(unix);
    let stem = format!(
        "report-{:04}-{:02}-{:02}-{:02}{:02}{:02}",
        at.0, at.1, at.2, at.3, at.4, at.5
    );
    let mut path = folder.join(format!("{stem}.zip"));
    let mut n = 2;
    while path.exists() {
        path = folder.join(format!("{stem}-{n}.zip"));
        n += 1;
    }
    let part = path.with_extension("zip.part");
    let tmp = folder.join(format!("{stem}.tmp.sqlite"));

    // Read once; both copies in the report leave the home location out.
    let settings = std::fs::read(settings_file)
        .ok()
        .map(|bytes| without_home(&String::from_utf8_lossy(&bytes)));
    let runs_dir = data_dir.join("runs");
    let chosen = chosen_runs(&runs_dir, week, now);
    let played = chosen.played.is_some();
    // The run with players, else the newest.
    let summarised = chosen
        .played
        .or_else(|| chosen.runs.first().map(|(name, _)| name.clone()));

    let mut left_out = Vec::new();
    let written = (|| -> Result<(u64, usize), String> {
        let file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
        let mut zip = Zip::new(file, dos_time(at));
        if let Some(text) = &settings {
            let name = settings_file
                .file_name()
                .map_or_else(|| "ds3sm.toml".into(), |n| n.to_string_lossy().into_owned());
            if let Err(e) = zip.add(&name, text.as_bytes()) {
                left_out.push(format!("{name} ({e})"));
            }
        }
        for log in [super::crashlog::FILE, "crash.log.old"] {
            plain_file(&mut zip, &data_dir.join(log), log, &mut left_out);
        }
        // The action records: two switches, and one line per attempt with
        // its time, kind and outcome (no Steam IDs, names, addresses or
        // paths: `actions::log`).
        #[cfg(feature = "actions")]
        {
            let switches = settings_file.with_file_name(ACTION_SWITCHES);
            plain_file(&mut zip, &switches, ACTION_SWITCHES, &mut left_out);
            let log = runs_dir.join(ACTION_LOG);
            plain_file(&mut zip, &log, &format!("runs/{ACTION_LOG}"), &mut left_out);
        }
        // Each run goes in right after its copy is made and is let go
        // then: one run in memory at a time.
        let mut runs = Vec::new();
        let mut latest = None;
        for (name, start) in chosen.runs {
            let src = runs_dir.join(&name);
            let copy = match std::fs::metadata(&src) {
                Ok(m) if too_big(m.len()) => Err(TOO_BIG.to_string()),
                _ => snapshot(&src, &tmp),
            };
            let bytes = match copy {
                Ok(bytes) => bytes,
                Err(e) => {
                    left_out.push(format!("runs/{name} ({e})"));
                    continue;
                }
            };
            if summarised.as_ref() == Some(&name) {
                latest = Some((name.clone(), clock(local(start)), summary_of(&bytes, &tmp)));
            }
            match zip.add(&format!("runs/{name}"), &bytes) {
                Ok(()) => runs.push(name),
                Err(e) => left_out.push(format!("runs/{name} ({e})")),
            }
        }
        // Last, so it names exactly the runs that went in.
        let program = crate::paths::exe_dir();
        let facts = Facts {
            made: clock(at),
            label: crate::version::label(),
            tier: crate::version::tier().into(),
            reach: crate::version::reach().into(),
            windows: crate::borderless::windows_build(),
            elevated: crate::win::is_admin(),
            data_dir: place(data_dir, &program),
            settings_file: place(settings_file, &program),
            settings: settings.clone(),
            runs,
            latest,
            played,
        };
        let count = facts.runs.len();
        zip.add("report.txt", report_text(&facts).as_bytes())?;
        let mut file = zip.finish()?;
        file.flush().map_err(|e| e.to_string())?;
        drop(file);
        let bytes = std::fs::metadata(&part).map_err(|e| e.to_string())?.len();
        std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
        Ok((bytes, count))
    })();
    match written {
        Ok((bytes, runs)) => Ok(Made {
            path,
            bytes,
            runs,
            left_out,
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(fail(&e))
        }
    }
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// `YYYY-MM-DD HH:MM:SS`.
fn clock(t: Civil) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.0, t.1, t.2, t.3, t.4, t.5
    )
}

/// A time as a zip entry holds it (MS-DOS form: `(time, date)`); before
/// 1980 counts as 1980-01-01.
fn dos_time(t: Civil) -> (u16, u16) {
    if t.0 < 1980 {
        return (0, (1 << 5) | 1);
    }
    let year = (t.0 - 1980).min(127) as u16;
    let time = ((t.3 as u16) << 11) | ((t.4 as u16) << 5) | (t.5 as u16 / 2);
    let date = (year << 9) | ((t.1 as u16) << 5) | t.2 as u16;
    (time, date)
}

// ---------------------------------------------------------------------------
// The zip container
// ---------------------------------------------------------------------------

/// The CRC-32 table (IEEE, reflected polynomial 0xEDB88320).
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// The CRC-32 a zip entry carries.
fn crc32(data: &[u8]) -> u32 {
    let mut c = u32::MAX;
    for &b in data {
        c = CRC_TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// Bit 11 of an entry's flags: the name is UTF-8.
const UTF8_NAMES: u16 = 1 << 11;
/// Version 2.0: deflate, no zip64.
const VERSION: u16 = 20;

/// A zip file being written to `out`: [`Zip::add`] each file, then
/// [`Zip::finish`].
struct Zip<W: Write> {
    out: W,
    /// Bytes written so far: the next local header's offset.
    offset: u64,
    /// The central directory's records, written at the end.
    central: Vec<u8>,
    count: u16,
    /// Every entry's time (MS-DOS form).
    time: (u16, u16),
}

impl<W: Write> Zip<W> {
    fn new(out: W, time: (u16, u16)) -> Self {
        Zip {
            out,
            offset: 0,
            central: Vec::new(),
            count: 0,
            time,
        }
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.out.write_all(bytes).map_err(|e| e.to_string())?;
        self.offset += bytes.len() as u64;
        Ok(())
    }

    /// Add a file: deflated, or stored when deflate would not make it
    /// smaller. Refused (nothing written) when it, or the zip with it,
    /// would need zip64.
    fn add(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        if too_big(data.len() as u64) {
            return Err(TOO_BIG.into());
        }
        if self.count == u16::MAX {
            return Err("too many files for one zip".into());
        }
        let crc = crc32(data);
        let packed = miniz_oxide::deflate::compress_to_vec(data, LEVEL);
        let (method, body): (u16, &[u8]) = if packed.len() < data.len() {
            (8, &packed)
        } else {
            (0, data)
        };
        let name = name.as_bytes();
        let header_len = 30 + name.len() as u64;
        if self.offset + header_len + body.len() as u64 >= ZIP_LIMIT {
            return Err("the zip would reach 4 GiB".into());
        }
        let offset = self.offset as u32;
        let (time, date) = self.time;
        // The fields both headers share, from "version needed" on.
        let mut common = Vec::with_capacity(26);
        common.extend_from_slice(&VERSION.to_le_bytes());
        common.extend_from_slice(&UTF8_NAMES.to_le_bytes());
        common.extend_from_slice(&method.to_le_bytes());
        common.extend_from_slice(&time.to_le_bytes());
        common.extend_from_slice(&date.to_le_bytes());
        common.extend_from_slice(&crc.to_le_bytes());
        common.extend_from_slice(&(body.len() as u32).to_le_bytes());
        common.extend_from_slice(&(data.len() as u32).to_le_bytes());
        common.extend_from_slice(&(name.len() as u16).to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes()); // extra field length

        let mut local = Vec::with_capacity(header_len as usize);
        local.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        local.extend_from_slice(&common);
        local.extend_from_slice(name);
        self.put(&local)?;
        self.put(body)?;

        let c = &mut self.central;
        c.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        c.extend_from_slice(&VERSION.to_le_bytes()); // made by: MS-DOS, 2.0
        c.extend_from_slice(&common);
        c.extend_from_slice(&0u16.to_le_bytes()); // comment length
        c.extend_from_slice(&0u16.to_le_bytes()); // disk number
        c.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        c.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        c.extend_from_slice(&offset.to_le_bytes());
        c.extend_from_slice(name);
        self.count += 1;
        Ok(())
    }

    /// Write the central directory and its end record; returns the output.
    fn finish(mut self) -> Result<W, String> {
        let start = self.offset;
        let size = self.central.len() as u64;
        if start + size + 22 >= ZIP_LIMIT {
            return Err("the zip would reach 4 GiB".into());
        }
        let central = std::mem::take(&mut self.central);
        self.put(&central)?;
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes()); // this disk
        end.extend_from_slice(&0u16.to_le_bytes()); // the directory's disk
        end.extend_from_slice(&self.count.to_le_bytes());
        end.extend_from_slice(&self.count.to_le_bytes());
        end.extend_from_slice(&(size as u32).to_le_bytes());
        end.extend_from_slice(&(start as u32).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes()); // comment length
        self.put(&end)?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::localtime::civil;

    fn u16_at(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([b[at], b[at + 1]])
    }
    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// Read a zip back through its central directory, as an unzip tool
    /// would: `(name, contents)`, each checked against its CRC and size.
    fn unzip(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
        let end = zip.len() - 22;
        assert_eq!(u32_at(zip, end), 0x0605_4B50);
        let count = u16_at(zip, end + 10) as usize;
        let size = u32_at(zip, end + 12) as usize;
        let mut at = u32_at(zip, end + 16) as usize;
        assert_eq!(at + size, end);
        let mut out = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(zip, at), 0x0201_4B50);
            let method = u16_at(zip, at + 10);
            let crc = u32_at(zip, at + 16);
            let packed = u32_at(zip, at + 20) as usize;
            let plain = u32_at(zip, at + 24) as usize;
            let name_len = u16_at(zip, at + 28) as usize;
            let local = u32_at(zip, at + 42) as usize;
            let name = String::from_utf8(zip[at + 46..at + 46 + name_len].to_vec()).unwrap();
            // The local header agrees with the directory.
            assert_eq!(u32_at(zip, local), 0x0403_4B50);
            assert_eq!(u16_at(zip, local + 8), method);
            assert_eq!(u32_at(zip, local + 14), crc);
            assert_eq!(u16_at(zip, local + 26) as usize, name_len);
            let body = &zip[local + 30 + name_len..local + 30 + name_len + packed];
            let data = match method {
                0 => body.to_vec(),
                8 => miniz_oxide::inflate::decompress_to_vec(body).unwrap(),
                m => panic!("method {m}"),
            };
            assert_eq!(data.len(), plain, "{name}");
            assert_eq!(crc32(&data), crc, "{name}");
            out.push((name, data));
            at += 46 + name_len;
        }
        out
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn a_written_zip_unpacks_to_the_same_files() {
        let text = "report line\n".repeat(500);
        let noise: Vec<u8> = (0..4000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let mut zip = Zip::new(Vec::new(), dos_time((2026, 12, 17, 14, 3, 22)));
        zip.add("report.txt", text.as_bytes()).unwrap();
        zip.add("runs/1797480306.sqlite", &noise).unwrap();
        zip.add("empty.txt", b"").unwrap();
        zip.add("crash.log", "ünïcode ✓".as_bytes()).unwrap();
        let bytes = zip.finish().unwrap();
        // The repeated text is deflated, the noise stored.
        assert!(bytes.len() < text.len());
        let files = unzip(&bytes);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "report.txt",
                "runs/1797480306.sqlite",
                "empty.txt",
                "crash.log"
            ]
        );
        assert_eq!(files[0].1, text.as_bytes());
        assert_eq!(files[1].1, noise);
        assert!(files[2].1.is_empty());
        assert_eq!(files[3].1, "ünïcode ✓".as_bytes());
    }

    #[test]
    fn dos_times() {
        // 14:03:22 → 14<<11 | 3<<5 | 11; 2026-12-17 → 46<<9 | 12<<5 | 17.
        assert_eq!(
            dos_time((2026, 12, 17, 14, 3, 22)),
            ((14 << 11) | (3 << 5) | 11, (46 << 9) | (12 << 5) | 17)
        );
        assert_eq!(dos_time((1970, 1, 1, 0, 0, 0)), (0, (1 << 5) | 1));
        assert_eq!(civil(1_797_480_306), (2026, 12, 17, 4, 5, 6));
    }

    fn facts() -> Facts {
        Facts {
            made: "2026-12-17 14:03:22".into(),
            label: "0.1.0-beta.2".into(),
            tier: "beta build".into(),
            reach: "reads the game and can write to it".into(),
            windows: Some(26100),
            elevated: true,
            data_dir: "the program's folder".into(),
            settings_file: "ds3sm.toml in the program's folder".into(),
            settings: Some("[window]\nrows = \"simple\"\n".into()),
            runs: vec!["1797480306.sqlite".into()],
            latest: Some((
                "1797480306.sqlite".into(),
                "2026-12-17 13:00:01".into(),
                "Ashen One  42 ms\n".into(),
            )),
            played: true,
        }
    }

    #[test]
    fn the_report_text_says_build_windows_settings_and_run() {
        let text = report_text(&facts());
        assert!(text.starts_with("ds3sm problem report\n"));
        for line in [
            "Made: 2026-12-17 14:03:22 (this PC's time)",
            "Build: ds3sm 0.1.0-beta.2 (beta build, reads the game and can write to it)",
            "Windows: build 26100",
            "Administrator rights: yes",
            "Data folder: the program's folder",
            "Settings file: ds3sm.toml in the program's folder",
            "Run files: 1797480306.sqlite",
            "rows = \"simple\"",
            "Latest run with players: 1797480306.sqlite, started 2026-12-17 13:00:01",
            "Ashen One  42 ms",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        // No run with players: the newest run, under its plain heading.
        let mut f = facts();
        f.played = false;
        let text = report_text(&f);
        assert!(
            text.lines()
                .any(|l| l == "Latest run: 1797480306.sqlite, started 2026-12-17 13:00:01"),
            "{text}"
        );
        let mut f = facts();
        f.settings = None;
        f.windows = None;
        f.elevated = false;
        f.runs.clear();
        f.latest = None;
        let text = report_text(&f);
        for line in [
            "Windows: build unknown",
            "Administrator rights: no",
            "Run files: none",
            "No settings file: every setting has its default.",
            "No run file in the runs folder.",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
    }

    /// An empty folder of this test's own.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ds3sm-report-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_latest_run_comes_first_and_a_week_reaches_back_7_days() {
        let dir = folder("runs");
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let day = 86_400;
        for start in [
            2_000_000_000 - 8 * day,
            2_000_000_000 - 2 * day,
            1_999_999_000,
        ] {
            std::fs::write(dir.join(format!("{start}.sqlite")), b"").unwrap();
        }
        // Not run files.
        std::fs::write(dir.join("players.sqlite"), b"").unwrap();
        std::fs::write(dir.join("1999999000.sqlite-wal"), b"").unwrap();
        let names = |week| -> Vec<String> {
            let chosen = chosen_runs(&dir, week, now);
            // Empty files are no databases: no run with players.
            assert_eq!(chosen.played, None);
            chosen.runs.into_iter().map(|(n, _)| n).collect()
        };
        assert_eq!(names(false), ["1999999000.sqlite"]);
        assert_eq!(
            names(true),
            [
                "1999999000.sqlite".to_string(),
                format!("{}.sqlite", 2_000_000_000 - 2 * day)
            ]
        );
        assert_eq!(chosen_runs(&dir.join("none"), true, now), Chosen::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A run database in `dir` started at `start`, with one player or none.
    fn run_db(dir: &Path, start: u64, player: bool) -> crate::store::Store {
        let db = crate::store::Store::open(&dir.join(format!("{start}.sqlite"))).unwrap();
        if player {
            db.upsert_peer(
                crate::model::SteamId(76_561_197_960_287_930),
                Some("Ashen One"),
                1,
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn the_newest_run_with_players_is_chosen_beside_the_newest_run() {
        let dir = folder("played");
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let day = 86_400;
        // Oldest first: a run with players 9 days ago, one 3 days ago
        // (closed), two empty waiting runs since, the newest still open.
        drop(run_db(&dir, 2_000_000_000 - 9 * day, true));
        drop(run_db(&dir, 2_000_000_000 - 3 * day, true));
        drop(run_db(&dir, 2_000_000_000 - day, false));
        let open = run_db(&dir, 1_999_999_000, false);
        let chosen = chosen_runs(&dir, false, now);
        let played = format!("{}.sqlite", 2_000_000_000 - 3 * day);
        assert_eq!(chosen.played.as_deref(), Some(played.as_str()));
        let names: Vec<&str> = chosen.runs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["1999999000.sqlite", played.as_str()]);
        // The week: every run of the last 7 days, the older run with
        // players not among them.
        let week: Vec<String> = chosen_runs(&dir, true, now)
            .runs
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            week,
            [
                "1999999000.sqlite".to_string(),
                format!("{}.sqlite", 2_000_000_000 - day),
                played.clone()
            ]
        );
        // The newest with players while the monitor still writes it.
        open.upsert_peer(crate::model::SteamId(76_561_197_960_287_931), None, 2)
            .unwrap();
        let chosen = chosen_runs(&dir, false, now);
        assert_eq!(chosen.played.as_deref(), Some("1999999000.sqlite"));
        assert_eq!(chosen.runs.len(), 1);
        drop(open);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_newest_runs_are_searched_for_players() {
        let dir = folder("lookback");
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        drop(run_db(&dir, 1_000_000_000, true));
        for i in 0..PLAYED_LOOKBACK as u64 {
            std::fs::write(dir.join(format!("{}.sqlite", 1_500_000_000 + i)), b"").unwrap();
        }
        let chosen = chosen_runs(&dir, false, now);
        assert_eq!(chosen.played, None);
        assert_eq!(chosen.runs.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn places_are_never_full_paths() {
        let program = Path::new(r"C:\Users\someone\Games\ds3sm");
        assert_eq!(place(program, program), "the program's folder");
        assert_eq!(
            place(&program.join("ds3sm.toml"), program),
            "ds3sm.toml in the program's folder"
        );
        // Windows compares paths without case.
        assert_eq!(
            place(
                Path::new(r"c:\users\SOMEONE\games\DS3SM\ds3sm.toml"),
                program
            ),
            "ds3sm.toml in the program's folder"
        );
        assert_eq!(
            place(Path::new(r"C:\Users\someone\Desktop"), program),
            "outside the program's folder"
        );
        // The empty path is the working folder.
        let here = std::env::current_dir().unwrap();
        assert_eq!(place(Path::new(""), &here), "the program's folder");
    }

    #[test]
    fn the_home_location_is_left_out_of_the_settings() {
        let left = |text: &str| without_home(text);
        let other = "# my settings\nenforce = false\n\n[window]\nrows = \"graph\"\n";
        // Both keys, odd spacing, a quoted key, a comment and CRLF endings.
        let text = format!("  home_lat=48.86 # Paris\r\n\"home_lon\"   =  \"2.35\"\n{other}");
        assert_eq!(left(&text), format!("{HOME_LEFT_OUT}\r\n{other}"));
        // One key, between other lines, the last line without an ending.
        let text = "enforce = false\nhome_lon = 2.35\nborderless = true";
        assert_eq!(
            left(text),
            format!("enforce = false\n{HOME_LEFT_OUT}\nborderless = true")
        );
        let text = "enforce = false\nhome_lat\t= -33.9";
        assert_eq!(left(text), format!("enforce = false\n{HOME_LEFT_OUT}"));
        // An old location kept as a comment goes too.
        assert_eq!(left("# home_lat = 1.5\n"), format!("{HOME_LEFT_OUT}\n"));
        // A byte-order mark before the key does not hide it.
        assert_eq!(
            left("\u{feff}home_lat = 1.5\n"),
            format!("{HOME_LEFT_OUT}\n")
        );
        // None: every byte the same, look-alike keys included.
        let text = "home = 1\nhome_latitude = 2\n# home location by hand\nx = \"home_lat\"\n";
        assert_eq!(left(text), text);
        assert_eq!(left(other), other);
        assert_eq!(left(""), "");
    }

    #[test]
    fn a_report_holds_the_settings_the_crash_log_and_a_copy_of_the_run() {
        let dir = folder("make");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        // A run database in WAL mode, still open: its rows sit in the -wal
        // file, which a byte copy of the main file would miss.
        let db = run_db(&runs, 1_797_480_306, true);
        assert!(runs.join("1797480306.sqlite-wal").is_file());
        // A newer empty run, as the monitor makes on its next start.
        let waiting = run_db(&runs, 1_797_480_906, false);
        let settings = dir.join("ds3sm.toml");
        std::fs::write(
            &settings,
            "home_lat = 48.86\nhome_lon = 2.35\n[window]\nrows = \"graph\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("crash.log"), "a crash\n").unwrap();
        #[cfg(feature = "actions")]
        {
            std::fs::write(dir.join(ACTION_SWITCHES), "auto_refresh = true\n").unwrap();
            std::fs::write(runs.join(ACTION_LOG), "1797480400\tleave\tleft 900 ms\n").unwrap();
        }

        let now = UNIX_EPOCH + Duration::from_secs(1_797_480_306 + 3600);
        let made = make(&dir, &settings, false, now).unwrap();
        drop(db);
        drop(waiting);
        assert_eq!(made.runs, 2);
        assert!(made.left_out.is_empty(), "{:?}", made.left_out);
        let name = made
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("report-") && name.ends_with(".zip"),
            "{name}"
        );
        assert_eq!(made.path.parent().unwrap(), dir.join(FOLDER));
        let bytes = std::fs::read(&made.path).unwrap();
        assert_eq!(bytes.len() as u64, made.bytes);
        let files = unzip(&bytes);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        let mut expected = vec!["ds3sm.toml", "crash.log"];
        #[cfg(feature = "actions")]
        expected.extend(["ds3sm-actions.toml", "runs/actions-log.tsv"]);
        expected.extend([
            "runs/1797480906.sqlite",
            "runs/1797480306.sqlite",
            "report.txt",
        ]);
        assert_eq!(names, expected);
        let file = |name: &str| &files.iter().find(|(n, _)| n == name).unwrap().1;
        let report = String::from_utf8(file("report.txt").clone()).unwrap();
        assert!(
            report.contains("Run files: 1797480906.sqlite, 1797480306.sqlite"),
            "{report}"
        );
        assert!(report.contains("rows = \"graph\""), "{report}");
        assert!(
            report.contains("Latest run with players: 1797480306.sqlite"),
            "{report}"
        );
        // The player has no ping samples, so the summary has no row for
        // them; the run file itself is checked below.
        assert!(report.contains("No players in this run."), "{report}");
        // No full path (it would name the Windows user), no home location,
        // in either copy of the settings.
        assert!(report.contains("Data folder: outside the program's folder"));
        let full = dir.to_string_lossy().into_owned();
        assert!(!report.contains(&full), "{report}");
        let toml = String::from_utf8(file("ds3sm.toml").clone()).unwrap();
        for text in [&report, &toml] {
            assert!(!text.contains("48.86") && !text.contains("2.35"), "{text}");
            assert!(text.contains(HOME_LEFT_OUT), "{text}");
        }
        assert_eq!(file("crash.log"), b"a crash\n");
        #[cfg(feature = "actions")]
        assert_eq!(
            file("runs/actions-log.tsv"),
            b"1797480400\tleave\tleft 900 ms\n"
        );
        // The copied run holds the row that was still in the -wal file.
        let copy = dir.join("copy.sqlite");
        std::fs::write(&copy, file("runs/1797480306.sqlite")).unwrap();
        let back = Connection::open(&copy).unwrap();
        let persona: String = back
            .query_row("SELECT persona FROM peer", [], |r| r.get(0))
            .unwrap();
        assert_eq!(persona, "Ashen One");
        drop(back);
        // No temporary file is left behind.
        let left: Vec<_> = std::fs::read_dir(dir.join(FOLDER))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_report_cut_short_is_cleaned_up_by_the_next() {
        assert!(leftover("report-2026-12-17-140322.zip.part"));
        assert!(leftover("report-2026-12-17-140322-2.zip.part"));
        assert!(leftover("report-2026-12-17-140322.tmp.sqlite"));
        assert!(leftover("report-2026-12-17-140322.tmp.sqlite-journal"));
        assert!(!leftover("report-2026-12-17-140322.zip"));
        assert!(!leftover("notes.zip.part"));
        let dir = folder("leftovers");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        let reports = dir.join(FOLDER);
        std::fs::create_dir_all(&reports).unwrap();
        let old = reports.join("report-2026-12-17-140322.zip");
        std::fs::write(&old, b"a finished report").unwrap();
        for stale in [
            "report-2026-12-17-140322-2.zip.part",
            "report-2026-12-17-140322.tmp.sqlite",
        ] {
            std::fs::write(reports.join(stale), b"cut short").unwrap();
        }
        let made = make(&dir, &dir.join("ds3sm.toml"), false, SystemTime::now()).unwrap();
        let mut left: Vec<PathBuf> = std::fs::read_dir(&reports)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        left.sort();
        let mut expected = vec![old, made.path];
        expected.sort();
        assert_eq!(left, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_of_4_gib_is_refused_before_it_is_read() {
        assert!(!too_big(0));
        assert!(!too_big(u64::from(u32::MAX) - 1));
        assert!(too_big(u64::from(u32::MAX)));
        assert!(too_big(5 << 30));
        let mut zip = Zip::new(Vec::new(), (0, 0));
        assert!(zip.add("small", b"fits").is_ok());
    }

    #[test]
    fn sizes_and_toasts() {
        assert_eq!(size(10), "1 KB");
        assert_eq!(size(250_000), "250 KB");
        assert_eq!(size(3_240_000), "3.2 MB");
        let made = Made {
            path: PathBuf::from(r"C:\x\reports\report-2026-12-17-140322.zip"),
            bytes: 3_240_000,
            runs: 1,
            left_out: Vec::new(),
        };
        let t = toast(&Ok(made.clone()));
        assert_eq!(
            t.text,
            "Saved report-2026-12-17-140322.zip (3.2 MB, 1 run file) in the reports folder."
        );
        assert_eq!(t.actions, [("Open folder", Some(Action::OpenReports))]);
        let t = toast(&Ok(Made {
            left_out: vec!["runs/1.sqlite (4 GiB or larger)".into()],
            runs: 0,
            ..made
        }));
        assert!(t.text.ends_with(
            "no run file) in the reports folder. Left out: runs/1.sqlite (4 GiB or larger)."
        ));
    }
}
