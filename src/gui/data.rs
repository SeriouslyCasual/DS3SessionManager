//! What the window does to files in the data folder itself: deleting old
//! run files (auto-purge) and adding a GeoLite2 City database the user
//! picked. Everything else in the data folder belongs to the monitor.
//!
//! # Auto-purge
//!
//! Only run databases go: a file in `runs/` named `<digits>.sqlite` (the
//! monitor's own naming, `paths::run_file`) and its two SQLite companions
//! (`-wal`, `-shm`). The player history, the shared-exit index, state
//! files, captures and anything else are never touched. A run is old when
//! both the start time in its name and the last write to any of its files
//! lie further back than the chosen number of days, so a run still being
//! written is never old.
//!
//! The purge runs only when the data folder is the folder of the
//! executable ([`own_folder`]): a window started by double-click. Started
//! from a folder that has its own `runs/` (how the research runs are kept),
//! nothing is deleted, whatever the setting says.
//!
//! # GeoLite2
//!
//! The user downloads GeoLite2 City with their own MaxMind account and
//! picks the file; the window checks that it is that database, copies it
//! into `geo/` under a temporary name and renames it into place. A monitor
//! that has the old file mapped keeps it: the rename then fails, the copy
//! stays beside it and is put in place at the next start
//! ([`finish_pending`]), before any monitor opens it. No web request is
//! made and no licence key is handled.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The copy of a picked database that waits for the next start.
const PENDING: &str = "GeoLite2-City.mmdb.new";
/// A picked file larger than this is not a City database (GeoLite2 City is
/// about 50 to 70 MB); it is read into memory once to be checked.
const DB_MAX_BYTES: u64 = 600 * 1024 * 1024;

/// Whether the data folder is the executable's own folder. Compared by
/// their real paths, so the working folder counts when it is that folder.
pub fn own_folder(data_dir: &Path, exe_dir: &Path) -> bool {
    let real = |p: &Path| {
        let p = if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        };
        std::fs::canonicalize(p).ok()
    };
    match (real(data_dir), real(exe_dir)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The start time, Unix seconds, in a run database's file name.
pub fn run_start(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".sqlite")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// The run files old enough to delete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PurgePlan {
    /// Every file that would go, companions included.
    pub files: Vec<PathBuf>,
    /// How many runs they belong to.
    pub runs: usize,
    pub bytes: u64,
}

/// Which files of `runs_dir` a purge after `days` days would delete at
/// `now` (see the module doc for the rule). A folder that can't be read
/// gives an empty plan.
pub fn purge_plan(runs_dir: &Path, days: u32, now: SystemTime) -> PurgePlan {
    let mut plan = PurgePlan::default();
    if days == 0 {
        return plan;
    }
    let limit = Duration::from_secs(u64::from(days) * 86_400);
    let Some(cutoff) = now.checked_sub(limit) else {
        return plan;
    };
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return plan;
    };
    // A plain file's size and last write; `None` for a folder, a link or a
    // file that can't be read.
    let plain = |p: &Path| {
        let m = std::fs::symlink_metadata(p).ok()?;
        m.is_file().then(|| (m.len(), m.modified().ok()))
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| run_start(n).is_some())
        .collect();
    names.sort();
    for name in names {
        let Some(start) = run_start(&name) else {
            continue;
        };
        let main = runs_dir.join(&name);
        let Some((size, Some(written))) = plain(&main) else {
            continue;
        };
        // A name too large to be a time is not a run file of ours.
        let Some(started) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(start)) else {
            continue;
        };
        let mut files = vec![(main, size)];
        let mut newest = written.max(started);
        for suffix in ["-wal", "-shm"] {
            let companion = runs_dir.join(format!("{name}{suffix}"));
            if let Some((size, written)) = plain(&companion) {
                // A companion with no readable time counts as just written.
                newest = newest.max(written.unwrap_or(now));
                files.push((companion, size));
            }
        }
        if newest >= cutoff {
            continue;
        }
        plan.runs += 1;
        for (path, size) in files {
            plan.bytes += size;
            plan.files.push(path);
        }
    }
    plan
}

/// Delete the files of `plan`. Returns how many files went and their size;
/// a file that can't be deleted (in use) is left for the next start.
pub fn purge(plan: &PurgePlan) -> (usize, u64) {
    let mut done = (0, 0);
    // A run file that stays keeps its companions: they hold its newest data.
    let mut kept: Option<String> = None;
    for path in &plan.files {
        let name = path.to_string_lossy();
        if kept
            .as_ref()
            .is_some_and(|main| name.starts_with(main.as_str()))
        {
            continue;
        }
        let size = std::fs::symlink_metadata(path).map_or(0, |m| m.len());
        if std::fs::remove_file(path).is_ok() {
            done.0 += 1;
            done.1 += size;
        } else if name.ends_with(".sqlite") {
            kept = Some(name.into_owned());
        }
    }
    done
}

/// A size for a sentence: "310 MB", "1.4 GB", "12 KB".
pub fn size_text(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.1} GB", b / (KB * KB * KB))
    } else if b >= KB * KB {
        format!("{:.0} MB", b / (KB * KB))
    } else {
        format!("{:.0} KB", (b / KB).ceil())
    }
}

/// Which City database the next monitor start uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Database {
    GeoLite,
    DbIp,
    /// Neither file is there: places are not shown.
    None,
}

impl Database {
    pub fn name(self) -> &'static str {
        match self {
            Database::GeoLite => "GeoLite2 City",
            Database::DbIp => "DB-IP City Lite",
            Database::None => "No database found",
        }
    }
}

/// The database in `data_dir`'s `geo/`: GeoLite2 when it is there, else
/// DB-IP.
pub fn database(data_dir: &Path) -> Database {
    if data_dir.join(crate::geo::GEOLITE_CITY).is_file() {
        Database::GeoLite
    } else if data_dir.join(crate::geo::FALLBACK_CITY).is_file() {
        Database::DbIp
    } else {
        Database::None
    }
}

/// Whether a picked database waits in `data_dir` for the next start.
pub fn pending(data_dir: &Path) -> bool {
    geo_dir(data_dir).join(PENDING).is_file()
}

fn geo_dir(data_dir: &Path) -> PathBuf {
    data_dir
        .join(crate::geo::GEOLITE_CITY)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Whether a database of this type (the name inside the file) is MaxMind's
/// City database, free or paid.
fn is_city_type(database_type: &str) -> bool {
    database_type.contains("City")
        && (database_type.contains("GeoLite2") || database_type.contains("GeoIP2"))
}

/// How a picked database was added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    /// In place: the next monitor start uses it.
    Now,
    /// The present file is in use; the new one replaces it at the next
    /// start of the window.
    AtNextStart,
}

/// Check that `picked` is a GeoLite2 City database and copy it into
/// `data_dir`'s `geo/` (see the module doc). The error is a sentence for
/// the user.
pub fn add_geolite(picked: &Path, data_dir: &Path) -> Result<Added, String> {
    let size = std::fs::metadata(picked)
        .map_err(|e| format!("The file could not be read: {e}"))?
        .len();
    if size > DB_MAX_BYTES {
        return Err("That file is too large to be a GeoLite2 City database.".into());
    }
    let kind = maxminddb::Reader::open_readfile(picked)
        .map(|r| r.metadata().database_type.clone())
        .map_err(|_| "That file is not a MaxMind database (.mmdb).".to_owned())?;
    if !is_city_type(&kind) {
        return Err(format!(
            "That file is a {kind} database. ds3sm needs GeoLite2 City."
        ));
    }
    let geo = geo_dir(data_dir);
    std::fs::create_dir_all(&geo).map_err(|e| format!("The geo folder could not be made: {e}"))?;
    let target = data_dir.join(crate::geo::GEOLITE_CITY);
    // Picking the file that is already in place changes nothing.
    if let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(picked),
        std::fs::canonicalize(&target),
    ) && a == b
    {
        return Ok(Added::Now);
    }
    let waiting = geo.join(PENDING);
    std::fs::copy(picked, &waiting).map_err(|e| format!("The file could not be copied: {e}"))?;
    Ok(if std::fs::rename(&waiting, &target).is_ok() {
        Added::Now
    } else {
        Added::AtNextStart
    })
}

/// Put a database that waited for this start in place. Returns whether one
/// was. Call it before a monitor opens the database.
pub fn finish_pending(data_dir: &Path) -> bool {
    let waiting = geo_dir(data_dir).join(PENDING);
    waiting.is_file() && std::fs::rename(&waiting, data_dir.join(crate::geo::GEOLITE_CITY)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ds3sm-data-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(plan: &PurgePlan) -> Vec<String> {
        let mut v: Vec<String> = plan
            .files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn only_run_databases_are_named_as_runs() {
        assert_eq!(run_start("1797229165.sqlite"), Some(1_797_229_165));
        for other in [
            "players.sqlite",
            "exit_index.sqlite",
            "1797229165.sqlite-wal",
            "1797229165.sqlite.bak",
            "oneway_20261214.pcapng",
            ".sqlite",
            "17a.sqlite",
            "-5.sqlite",
        ] {
            assert_eq!(run_start(other), None, "{other}");
        }
    }

    /// Old runs go with their companions; a young run, the player history
    /// and every other file stay, however old they are.
    #[test]
    fn the_plan_takes_old_runs_and_nothing_else() {
        let dir = temp("plan");
        let now = SystemTime::now();
        let unix = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let old = unix - 40 * DAY;
        let young = unix - 3 * DAY;
        for name in [
            format!("{old}.sqlite"),
            format!("{old}.sqlite-wal"),
            format!("{old}.sqlite-shm"),
            format!("{young}.sqlite"),
            "players.sqlite".into(),
            "exit_index.sqlite".into(),
            "capture.pcapng".into(),
            format!("{old}.sqlite.bak"),
            format!("{old}.txt"),
        ] {
            std::fs::write(dir.join(name), b"12345").unwrap();
        }
        // A folder named like a run is not a run file.
        std::fs::create_dir(dir.join(format!("{}.sqlite", old - 1))).unwrap();

        // The files were written a moment ago, so by the clock nothing is
        // old: a run still being written never goes.
        assert_eq!(purge_plan(&dir, 30, now), PurgePlan::default());
        // Forty-one days on, every file was last written that long ago.
        let later = now + Duration::from_secs(41 * DAY);
        let plan = purge_plan(&dir, 30, later);
        assert_eq!(
            names(&plan),
            [
                format!("{old}.sqlite"),
                format!("{old}.sqlite-shm"),
                format!("{old}.sqlite-wal"),
                format!("{young}.sqlite"),
            ]
        );
        assert_eq!((plan.runs, plan.bytes), (2, 20));
        // With a longer age chosen, the same runs are not old enough.
        assert!(
            purge_plan(&dir, 60, now + Duration::from_secs(35 * DAY))
                .files
                .is_empty()
        );
        // Off, or a folder that is not there: nothing.
        assert_eq!(purge_plan(&dir, 0, later), PurgePlan::default());
        assert_eq!(
            purge_plan(&dir.join("missing"), 30, later),
            PurgePlan::default()
        );

        assert_eq!(purge(&plan), (4, 20));
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let mut want = vec![
            "capture.pcapng".to_owned(),
            "exit_index.sqlite".to_owned(),
            "players.sqlite".to_owned(),
            format!("{}.sqlite", old - 1),
            format!("{old}.sqlite.bak"),
            format!("{old}.txt"),
        ];
        want.sort();
        assert_eq!(left, want);
        // A second purge of the same plan finds nothing left.
        assert_eq!(purge(&plan), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The start time in the name counts too: a file whose clock says
    /// "written long ago" but whose run started lately stays.
    #[test]
    fn a_run_is_as_young_as_its_name_says() {
        let dir = temp("name");
        let now = SystemTime::now();
        let unix = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let later = now + Duration::from_secs(40 * DAY);
        // Started (by its name) 5 days before `later`, written 40 days
        // before it.
        std::fs::write(dir.join(format!("{}.sqlite", unix + 35 * DAY)), b"x").unwrap();
        assert!(purge_plan(&dir, 30, later).files.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_exe_folder_is_recognised_by_its_real_path() {
        let dir = temp("own");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(own_folder(&dir, &dir));
        assert!(own_folder(&sub.join(".."), &dir));
        assert!(!own_folder(&sub, &dir));
        assert!(!own_folder(&dir.join("missing"), &dir));
        // The empty path is the working folder.
        let cwd = std::env::current_dir().unwrap();
        assert!(own_folder(Path::new(""), &cwd));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sizes_read_plainly() {
        assert_eq!(size_text(0), "0 KB");
        assert_eq!(size_text(1), "1 KB");
        assert_eq!(size_text(12 * 1024), "12 KB");
        assert_eq!(size_text(310 * 1024 * 1024), "310 MB");
        assert_eq!(size_text(1_500 * 1024 * 1024), "1.5 GB");
    }

    #[test]
    fn only_a_maxmind_city_database_is_taken() {
        assert!(is_city_type("GeoLite2-City"));
        assert!(is_city_type("GeoIP2-City"));
        for other in ["GeoLite2-Country", "GeoLite2-ASN", "DBIP-City-Lite", ""] {
            assert!(!is_city_type(other), "{other}");
        }
        let dir = temp("db");
        let picked = dir.join("notes.mmdb");
        std::fs::write(&picked, b"not a database").unwrap();
        let said = add_geolite(&picked, &dir).unwrap_err();
        assert_eq!(said, "That file is not a MaxMind database (.mmdb).");
        assert!(add_geolite(&dir.join("missing.mmdb"), &dir).is_err());
        // Nothing was written for a refused file.
        assert_eq!(database(&dir), Database::None);
        assert!(!pending(&dir) && !finish_pending(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_database_in_use_and_a_waiting_one() {
        let dir = temp("which");
        let geo = geo_dir(&dir);
        std::fs::create_dir_all(&geo).unwrap();
        assert_eq!(database(&dir), Database::None);
        std::fs::write(dir.join(crate::geo::FALLBACK_CITY), b"d").unwrap();
        assert_eq!(database(&dir), Database::DbIp);
        // A picked copy that could not be put in place waits, then is.
        std::fs::write(geo.join(PENDING), b"g").unwrap();
        assert!(pending(&dir));
        assert_eq!(database(&dir), Database::DbIp);
        assert!(finish_pending(&dir));
        assert!(!pending(&dir));
        assert_eq!(database(&dir), Database::GeoLite);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
