//! Where ds3sm keeps its data: the single place that resolves the data
//! folder and the well-known files in it.
//!
//! # The data folder
//!
//! The data folder holds `runs/` (one database per monitor run, the player
//! history, the shared-exit index, small state files) and `geo/` (the GeoIP
//! databases and network lists). It is chosen once per process, in this
//! order:
//!
//! 1. the global `--data-dir <path>` flag;
//! 2. the working folder, if it already has a `runs` or `geo` folder (how
//!    ds3sm has always worked from a terminal, and how a second checkout can
//!    share one data folder by being started from it);
//! 3. the folder of the executable (a program started by double-click has
//!    no meaningful working folder).
//!
//! The settings file (`ds3sm.toml`, see `config.rs`) is not part of this: it
//! always stays next to the executable.
//!
//! When the working folder is chosen, the data folder is the *empty* path,
//! so `runs/players.sqlite` stays exactly that relative path, as before.
//!
//! # Command-line defaults
//!
//! The clap defaults keep their short relative form (`geo/...`, `runs/...`)
//! so `--help` stays readable. [`or_default`] turns a value that is still the
//! default into the file in the data folder; any other value is a path the
//! user typed and is used as given.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// Well-known files, relative to the data folder. The City databases are in
// `geo.rs` (their default depends on the build) and the player history is
// `history::DEFAULT_PATH`.
/// The shared-exit index (`netclass::ExitIndex`).
pub const EXIT_INDEX: &str = "runs/exit_index.sqlite";
/// The ASN database (DB-IP ASN Lite).
pub const ASN_DB: &str = "geo/dbip-asn-lite.mmdb";
/// The published VPN list (X4BNet lists_vpn).
pub const VPN_LIST: &str = "geo/x4b-vpn-ipv4.txt";
/// The published VPN and datacenter list (X4BNet lists_vpn).
pub const DC_LIST: &str = "geo/x4b-datacenter-ipv4.txt";

/// The `--data-dir` value, set once by `main` before anything reads a path.
static FLAG: OnceLock<Option<PathBuf>> = OnceLock::new();
/// The resolved data folder (see the module doc).
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Record the `--data-dir` flag. Call it first thing in `main`; a second
/// call, or one after [`data_dir`] has been resolved, has no effect.
pub fn set_flag(flag: Option<PathBuf>) {
    let _ = FLAG.set(flag);
}

/// The folder of the running executable (empty if it can't be found).
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// The resolution order of the module doc, as a pure function so it can be
/// tested on temporary folders. `cwd` may be the empty path, meaning the
/// working folder itself (paths then stay relative).
pub fn resolve_data_dir(flag: Option<&Path>, cwd: &Path, exe_dir: &Path) -> PathBuf {
    if let Some(f) = flag {
        return f.to_path_buf();
    }
    if cwd.join("runs").is_dir() || cwd.join("geo").is_dir() {
        return cwd.to_path_buf();
    }
    exe_dir.to_path_buf()
}

/// The data folder, resolved on first use and then fixed for the process.
pub fn data_dir() -> &'static Path {
    DATA_DIR.get_or_init(|| {
        let flag = FLAG.get().cloned().flatten();
        resolve_data_dir(flag.as_deref(), Path::new(""), &exe_dir())
    })
}

/// A path relative to the data folder. An absolute `rel` is returned as is
/// (that's how `Path::join` works).
pub fn data_path(rel: impl AsRef<Path>) -> PathBuf {
    data_dir().join(rel)
}

/// `runs/` in the data folder.
pub fn runs_dir() -> PathBuf {
    data_path("runs")
}

/// The database of a monitor run started at `unix` (seconds).
pub fn run_file(unix: i128) -> PathBuf {
    runs_dir().join(format!("{unix}.sqlite"))
}

/// A small state file in `runs/` (window state, test marks).
pub fn state_file(name: &str) -> PathBuf {
    runs_dir().join(name)
}

/// A command-line path whose clap default is `default`: still the default
/// means the file in the data folder, anything else is used as given.
pub fn or_default(given: PathBuf, default: &str) -> PathBuf {
    rebase(data_dir(), given, default)
}

/// A Windows tool (`netsh.exe`, `reg.exe`, ...) by its absolute path in
/// `System32`. A bare name would be looked up in the executable's own folder
/// first, and ds3sm often runs elevated. The folder comes from Windows
/// itself ([`system_dir`]), never from the environment (`SystemRoot` and
/// `windir` are the caller's to set, and an elevated program must not
/// trust them); only if Windows can't say is `C:\Windows\System32` used.
pub fn system_tool(name: &str) -> PathBuf {
    system_tool_in(system_dir(), name)
}

/// The `System32` folder, from `GetSystemDirectoryW`. `None` if the call
/// fails (or off Windows).
fn system_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
        let mut buf = vec![0u16; 260];
        for _ in 0..2 {
            // SAFETY: the call writes at most `buf.len()` UTF-16 units into
            // `buf` and returns the length without the final NUL, or the
            // size needed (with it) when `buf` is too small, or 0 on failure.
            let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
            if n == 0 {
                return None;
            }
            if n < buf.len() {
                return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
            }
            buf.resize(n, 0);
        }
    }
    None
}

/// A command for one of Windows' command-line tools ([`system_tool`]),
/// started without a console window of its own. The window program has no
/// console, so Windows would otherwise open one for each such tool: a
/// black window flashing up for a moment. Its output is still captured.
pub fn system_command(name: &str) -> std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = std::process::Command::new(system_tool(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `CREATE_NO_WINDOW`.
        command.creation_flags(0x0800_0000);
    }
    command
}

/// [`system_tool`] with the `System32` folder passed in (pure, for the
/// tests).
fn system_tool_in(system32: Option<PathBuf>, name: &str) -> PathBuf {
    system32
        .filter(|d| d.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32"))
        .join(name)
}

/// [`or_default`] with the data folder passed in (pure, for the tests).
fn rebase(base: &Path, given: PathBuf, default: &str) -> PathBuf {
    if given == Path::new(default) {
        base.join(default)
    } else {
        given
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh empty folder under the system temp folder.
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ds3sm-paths-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn flag_wins_over_everything() {
        let cwd = temp("flag");
        std::fs::create_dir_all(cwd.join("runs")).unwrap();
        let got = resolve_data_dir(Some(Path::new("elsewhere")), &cwd, Path::new("exe"));
        assert_eq!(got, PathBuf::from("elsewhere"));
    }

    #[test]
    fn working_folder_with_runs_or_geo_is_used() {
        for sub in ["runs", "geo"] {
            let cwd = temp(sub);
            std::fs::create_dir_all(cwd.join(sub)).unwrap();
            assert_eq!(resolve_data_dir(None, &cwd, Path::new("exe")), cwd);
        }
    }

    #[test]
    fn otherwise_the_exe_folder() {
        let cwd = temp("empty");
        // A file called `runs` is not a data folder.
        std::fs::write(cwd.join("runs"), "").unwrap();
        assert_eq!(
            resolve_data_dir(None, &cwd, Path::new("exe")),
            PathBuf::from("exe")
        );
    }

    #[test]
    fn system_tools_have_an_absolute_path() {
        assert_eq!(
            system_tool_in(Some(PathBuf::from(r"D:\Win\System32")), "netsh.exe"),
            PathBuf::from(r"D:\Win\System32\netsh.exe")
        );
        // Unknown or relative: the default folder, never a bare name.
        for dir in [None, Some(PathBuf::from("System32")), Some(PathBuf::new())] {
            assert_eq!(
                system_tool_in(dir, "netsh.exe"),
                PathBuf::from(r"C:\Windows\System32\netsh.exe")
            );
        }
        // Windows' own answer: an absolute System32 folder, whatever the
        // environment says.
        let dir = system_dir().unwrap();
        assert!(dir.is_absolute(), "{}", dir.display());
        assert!(
            dir.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("System32")),
            "{}",
            dir.display()
        );
        assert_eq!(system_tool("netsh.exe"), dir.join("netsh.exe"));
    }

    #[test]
    fn defaults_move_to_the_data_folder_and_user_paths_stay() {
        let base = Path::new("data");
        assert_eq!(
            rebase(base, EXIT_INDEX.into(), EXIT_INDEX),
            Path::new("data").join(EXIT_INDEX)
        );
        assert_eq!(
            rebase(base, "mine.sqlite".into(), EXIT_INDEX),
            PathBuf::from("mine.sqlite")
        );
        // The working folder as the data folder keeps the old relative path.
        assert_eq!(
            rebase(Path::new(""), EXIT_INDEX.into(), EXIT_INDEX),
            PathBuf::from(EXIT_INDEX)
        );
    }
}
