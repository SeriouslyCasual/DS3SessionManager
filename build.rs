//! Build script: copies `steam_api64.dll` next to the built executable.
//!
//! # What a build script is
//!
//! If a crate has a `build.rs`, Cargo compiles and runs it **before**
//! compiling the crate itself. Build scripts can generate code, compile C
//! libraries, or (as here) prepare files. They talk to Cargo by printing lines
//! that start with `cargo:`, such as `cargo:warning=...` or
//! `cargo:rerun-if-changed=...`.
//!
//! # Why it's needed
//!
//! `steamworks-sys` links the program against `steam_api64.dll`, and Windows
//! looks for that DLL **next to the .exe** when the program starts. If it's
//! missing, the program can't even launch. The game folder has its own copy,
//! but it dates from 2016 and lacks the "flat" API functions this program calls, so the build
//! uses the copy from the Steamworks SDK that `steamworks-sys` links against:
//! the SDK named by `STEAM_SDK_LOCATION` if set, else the one bundled inside
//! the crate.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

// Steps:
//   1. Tell Cargo when to rerun this script: when build.rs, Cargo.lock,
//      `STEAM_SDK_LOCATION` or `CARGO_HOME` change, and when a copied DLL is
//      missing (so a deleted copy is restored).
//   2. Do nothing on non-Windows targets.
//   3. Work out target/<profile>/ from OUT_DIR, which Cargo sets to
//      target/<profile>/build/ds3sm-<hash>/out (three folders deeper).
//   4. Find the DLL and copy it there, and into deps/ where `cargo test`
//      runs from.
// `let Some(x) = ... else { return; };` is *let-else*: continue with `x` if the
// pattern matches, otherwise leave the function.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-env-changed=STEAM_SDK_LOCATION");
    println!("cargo:rerun-if-env-changed=CARGO_HOME");
    if env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    admin_manifest();
    icon_resource();
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    // OUT_DIR = target/<profile>/build/ds3sm-<hash>/out
    let Some(profile_dir) = out_dir.ancestors().nth(3).map(Path::to_path_buf) else {
        return;
    };
    let dests = [
        profile_dir.join("steam_api64.dll"),
        profile_dir.join("deps").join("steam_api64.dll"),
    ];
    // A missing path counts as changed, so Cargo reruns this script until the
    // copy exists again. `fs::copy` keeps the SDK file's older modified time,
    // so a present copy never triggers a rerun by itself.
    for dest in &dests {
        println!("cargo:rerun-if-changed={}", dest.display());
    }
    match find_dll() {
        Some(dll) => {
            println!("cargo:rerun-if-changed={}", dll.display());
            for dest in &dests {
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                // Already there and identical: nothing to do. This also
                // avoids a failed copy (and its warning, which Cargo would
                // replay on later builds) while a running ds3sm program keeps
                // the DLL open.
                if same_contents(&dll, dest) {
                    continue;
                }
                if let Err(e) = fs::copy(&dll, dest) {
                    println!(
                        "cargo:warning=could not copy steam_api64.dll to {}: {e}",
                        dest.display()
                    );
                }
            }
        }
        None => println!(
            "cargo:warning=steam_api64.dll not found (STEAM_SDK_LOCATION or the cargo registry); copy it next to the ds3sm executables manually"
        ),
    }
}

/// Make the window program (`ds3sm.exe`) ask for administrator rights when
/// it starts: the monitor needs them for packet tracing and the firewall
/// rules, and a window has no terminal to be started elevated from.
///
/// The request is an *application manifest* the linker embeds in the exe
/// (two MSVC linker options, so no extra tool or crate is needed). Windows
/// then shows its usual prompt on every start.
///
/// Only release builds of the `gui` feature get it, and only for the MSVC
/// toolchain. A debug build starts without the prompt, so it can be run and
/// tested from an ordinary terminal (the monitor then says what it can't
/// do). `DS3SM_NO_ADMIN_MANIFEST=1` leaves it out of a release build too,
/// for measurements from an ordinary terminal.
fn admin_manifest() {
    println!("cargo:rerun-if-env-changed=DS3SM_NO_ADMIN_MANIFEST");
    let release = env::var("PROFILE").is_ok_and(|p| p == "release");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc");
    let gui = env::var_os("CARGO_FEATURE_GUI").is_some();
    let off = env::var_os("DS3SM_NO_ADMIN_MANIFEST").is_some_and(|v| !v.is_empty());
    if release && msvc && gui && !off {
        println!("cargo:rustc-link-arg-bin=ds3sm=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=ds3sm=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'"
        );
    }
}

/// Give both programs the app icon (`assets/icon/ds3sm.ico`, made from the
/// vector drawing beside it).
///
/// Windows finds an exe's icon in its *resources*: data the linker stores
/// in the exe beside the code. The usual way to make them is Windows' own
/// resource compiler; this writes the compiled form (a `.res` file) itself,
/// which is short, and hands it to the linker. So the build needs no extra
/// tool and no extra package.
///
/// An `.ico` holds one picture per size. In an exe each picture is its own
/// resource (type 3, numbered from 1), and one more resource (type 14, the
/// "icon group") lists them with their sizes; Windows takes the first group
/// it finds as the exe's icon and picks the picture that fits. The window
/// asks for group 1 by number (`gui/winframe.rs`, `exe_icon`).
fn icon_resource() {
    let Some(root) = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        return;
    };
    let ico = root.join("assets").join("icon").join("ds3sm.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    if !env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        return;
    }
    let Ok(bytes) = fs::read(&ico) else {
        println!("cargo:warning=no app icon: {} can't be read", ico.display());
        return;
    };
    let Some(res) = icon_res(&bytes) else {
        println!(
            "cargo:warning=no app icon: {} is not an icon file",
            ico.display()
        );
        return;
    };
    let Some(out) = env::var_os("OUT_DIR").map(|d| PathBuf::from(d).join("icon.res")) else {
        return;
    };
    if fs::write(&out, res).is_ok() {
        println!("cargo:rustc-link-arg-bins={}", out.display());
    }
}

/// The compiled resources of an `.ico` file's pictures, or `None` when the
/// bytes are not an icon file.
fn icon_res(ico: &[u8]) -> Option<Vec<u8>> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    let u16_at = |at: usize| Some(u16::from_le_bytes(ico.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(ico.get(at..at + 4)?.try_into().ok()?));
    // The file's header: 0, 1 (= icon), the number of pictures.
    if u16_at(0)? != 0 || u16_at(2)? != 1 {
        return None;
    }
    let count = u16_at(4)?;
    if count == 0 {
        return None;
    }
    // A `.res` file starts with one empty resource.
    let mut res = Vec::new();
    res_entry(&mut res, 0, 0, 0, 0, &[]);
    // The group's list: the same header, then per picture the first 12
    // bytes of the file's entry (sizes, colours, length) and the picture's
    // resource number in place of its position in the file.
    let mut group = Vec::new();
    group.extend_from_slice(ico.get(0..6)?);
    for n in 0..count {
        let entry = 6 + 16 * usize::from(n);
        let len = u32_at(entry + 8)? as usize;
        let at = u32_at(entry + 12)? as usize;
        let picture = ico.get(at..at.checked_add(len)?)?;
        let id = n + 1;
        // 0x1010: the flags the resource compiler gives a picture.
        res_entry(&mut res, RT_ICON, id, 0x1010, 0x0409, picture);
        group.extend_from_slice(ico.get(entry..entry + 12)?);
        group.extend_from_slice(&id.to_le_bytes());
    }
    // 0x1030: the flags the resource compiler gives a group.
    res_entry(&mut res, RT_GROUP_ICON, 1, 0x1030, 0x0409, &group);
    Some(res)
}

/// One resource in a `.res` file: a 32-byte header (the data's length, the
/// header's length, the type and the number, each as 0xFFFF and a 16-bit
/// number, then flags and language), the data, and zeros up to a multiple
/// of four bytes.
fn res_entry(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    for number in [kind, id] {
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&number.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // data version
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&language.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // version
    out.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Whether both files can be read and hold the same bytes (the DLL is
/// about 300 KB, so reading both is cheap).
fn same_contents(a: &Path, b: &Path) -> bool {
    matches!((fs::read(a), fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

/// The DLL inside an SDK folder (the layout `steamworks-sys` links from).
fn sdk_dll(sdk: &Path) -> PathBuf {
    sdk.join("redistributable_bin")
        .join("win64")
        .join("steam_api64.dll")
}

/// Where the DLL comes from: the SDK named by `STEAM_SDK_LOCATION` (as
/// `steamworks-sys` itself honours it), else the crate's bundled SDK in the
/// cargo registry.
fn find_dll() -> Option<PathBuf> {
    if let Some(sdk) = env::var_os("STEAM_SDK_LOCATION") {
        let dll = sdk_dll(Path::new(&sdk));
        return dll.exists().then_some(dll);
    }
    find_registry_dll()
}

/// The `steamworks-sys` version Cargo.lock pins, e.g. `0.13.0`.
fn locked_version() -> Option<String> {
    let dir = env::var_os("CARGO_MANIFEST_DIR")?;
    let lock = fs::read_to_string(Path::new(&dir).join("Cargo.lock")).ok()?;
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() == "name = \"steamworks-sys\"" {
            let v = lines.next()?.trim().strip_prefix("version = \"")?;
            return v.strip_suffix('"').map(str::to_string);
        }
    }
    None
}

/// `0.13.10` as numbers, so it sorts after `0.13.9`.
fn version_key(v: &str) -> Vec<u64> {
    v.split(['.', '-', '+'])
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

/// Look in the cargo registry sources for steamworks-sys's redistributable.
// Cargo downloads crate sources into $CARGO_HOME/registry/src/<index>/<crate>-<version>/.
// The search looks there for steamworks-sys and picks the version Cargo.lock
// pins, falling back to the highest version found. `?` on an `Option`
// returns `None` early if a folder can't be read.
fn find_registry_dll() -> Option<PathBuf> {
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".cargo")))?;
    let src = cargo_home.join("registry").join("src");
    let mut candidates = Vec::new();
    for index in fs::read_dir(&src).ok()?.flatten() {
        let Ok(krates) = fs::read_dir(index.path()) else {
            continue;
        };
        for krate in krates.flatten() {
            let name = krate.file_name().to_string_lossy().into_owned();
            if let Some(version) = name.strip_prefix("steamworks-sys-") {
                let dll = sdk_dll(&krate.path().join("lib").join("steam"));
                if dll.exists() {
                    candidates.push((version.to_string(), dll));
                }
            }
        }
    }
    if let Some(locked) = locked_version()
        && let Some((_, dll)) = candidates.iter().find(|(v, _)| *v == locked)
    {
        return Some(dll.clone());
    }
    candidates
        .into_iter()
        .max_by_key(|(v, _)| version_key(v))
        .map(|(_, p)| p)
}
