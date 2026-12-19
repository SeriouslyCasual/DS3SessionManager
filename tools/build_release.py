#!/usr/bin/env python3
"""Build the ds3sm window program and pack it as a ready-to-run zip.

    python -I tools/build_release.py --geo <folder>
    python -I tools/build_release.py --dry-run          # print the plan only
    python -I tools/build_release.py --geo <folder> --skip-build --exe <path>

It works on the source tree it sits in (the folder above tools/), from any
current folder. It needs Windows, the Rust toolchain for
x86_64-pc-windows-msvc and Python 3.11 or newer, and nothing outside
Python's standard library.

What it does:

1. Builds the window program with the default features:

       cargo build --release --locked --bin ds3sm --target-dir target/zip

   with the C runtime linked in statically (no Visual C++ Redistributable
   needed), the source paths in the exe mapped to neutral ones (the source
   tree becomes `.`, the home folder `~`) and no debug information. The
   build script puts steam_api64.dll beside the exe.
2. Checks that the exe does not import the Visual C++ runtime
   (VCRUNTIME140, MSVCP140).
3. Packs ds3sm-<version>-win64.zip into --out (default: dist in the source
   tree). <version> is the one the program shows in Settings > About: the
   version in Cargo.toml with `-beta.N`, N being BETA in src/version.rs.
   The entries are sorted and carry a fixed time, so the same files give
   the same zip. The zip is then opened again and its list compared with
   the plan, and its size and SHA-256 are printed.

The zip holds one folder, ds3sm\\, with:

    ds3sm.exe, steam_api64.dll
    LICENSE
    THIRD_PARTY_NOTICES.txt     (a copy of THIRD_PARTY_NOTICES.md)
    THIRD_PARTY_LICENCES.txt
    geo\\dbip-city-lite.mmdb, geo\\dbip-asn-lite.mmdb,
    geo\\x4b-vpn-ipv4.txt, geo\\x4b-datacenter-ipv4.txt

The four geo files are not part of the source: download them yourself into
one folder, under these names, and pass that folder with --geo.
THIRD_PARTY_NOTICES.md names their sources and licences. Nothing else from
that folder goes into the zip.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import struct
import subprocess
import sys
import tomllib
import zipfile
from collections.abc import Callable
from pathlib import Path

DEFAULT_TREE = Path(__file__).resolve().parent.parent
TARGET_DIR = Path("target") / "zip"
BIN = "ds3sm"
DLL = "steam_api64.dll"
TOP = "ds3sm"
VERSION_RS = Path("src") / "version.rs"
# (source in the tree, name in the zip's folder)
TEXT_FILES = (
    ("LICENSE", "LICENSE"),
    ("THIRD_PARTY_NOTICES.md", "THIRD_PARTY_NOTICES.txt"),
    ("THIRD_PARTY_LICENCES.txt", "THIRD_PARTY_LICENCES.txt"),
)
# The data files the program reads from geo\, by the names it expects.
GEO_FILES = (
    "dbip-city-lite.mmdb",
    "dbip-asn-lite.mmdb",
    "x4b-vpn-ipv4.txt",
    "x4b-datacenter-ipv4.txt",
)
# Stand-in for every entry's time: zip's earliest date, so the bytes do not
# depend on when or from which copies of the files the zip was made.
ZIP_TIME = (1980, 1, 1, 0, 0, 0)
ZIP_LEVEL = 6
# Imports that mean the C runtime was not linked in statically.
CRT_DLL_PREFIXES = ("vcruntime", "msvcp")


class BuildError(Exception):
    """A problem that stops the build or the packing."""


# ---------------------------------------------------------------------------
# version
# ---------------------------------------------------------------------------


def label(tree: Path) -> str:
    """The version the window program names itself by: the Cargo.toml
    version and `-beta.<BETA>` from src/version.rs."""
    try:
        with open(tree / "Cargo.toml", "rb") as f:
            version = tomllib.load(f)["package"]["version"]
        text = (tree / VERSION_RS).read_text(encoding="utf-8")
    except (OSError, KeyError, tomllib.TOMLDecodeError) as e:
        raise BuildError(f"can't read the version: {e}") from None
    m = re.search(r"(?m)^\s*pub\s+const\s+BETA\s*:\s*u32\s*=\s*(\d+)\s*;", text)
    if not m:
        raise BuildError(f"no `pub const BETA: u32 = N;` in {VERSION_RS}")
    out = f"{version}-beta.{int(m.group(1))}"
    if not re.fullmatch(r"[0-9A-Za-z][0-9A-Za-z.+-]{0,40}", out):
        raise BuildError(f"version {out!r}: use letters, digits, '.', '+', '-' (at most 41)")
    return out


def zip_name(version: str) -> str:
    return f"ds3sm-{version}-win64.zip"


# ---------------------------------------------------------------------------
# the build
# ---------------------------------------------------------------------------


def _norm(p: str) -> str:
    return os.path.normcase(os.path.normpath(p))


def _inside(path: str, folder: str) -> bool:
    """`path` is `folder` or lies under it (case-insensitive on Windows)."""
    p, f = _norm(path), _norm(folder)
    return p == f or p.startswith(f.rstrip("\\/") + os.sep)


def remap_pairs(
    tree: Path, target: Path, *, home: Path | None = None, env: dict | None = None
) -> list[tuple[str, str]]:
    """(source prefix, replacement) pairs for `--remap-path-prefix`.

    rustc applies the LAST matching pair, so a folder comes after every
    folder that holds it: the home folder first (`~`), then CARGO_HOME and
    RUSTUP_HOME when they lie outside it (`/cargo`, `/rustup`; inside it,
    `~` covers them), then the target folder (`/target`) and the source tree
    (`.`) last. Each path is given as written and, if different, resolved.
    """
    env = os.environ if env is None else env
    home = Path.home() if home is None else home
    wanted: list[tuple[Path, str]] = [(home, "~")]
    for var, dst in (("CARGO_HOME", "/cargo"), ("RUSTUP_HOME", "/rustup")):
        value = env.get(var)
        if value and not _inside(str(Path(value).resolve()), str(home.resolve())):
            wanted.append((Path(value), dst))
    wanted += [(target, "/target"), (tree, ".")]
    pairs: list[tuple[str, str]] = []
    seen: set[str] = set()
    for src, dst in wanted:
        for form in (str(src), str(src.resolve())):
            if _norm(form) not in seen:
                seen.add(_norm(form))
                pairs.append((form, dst))
    # Stable: equal depths keep the order above (the tree stays last among
    # its siblings); a deeper folder, which may lie inside one before it, wins.
    return sorted(pairs, key=lambda pd: len(Path(pd[0]).parts))


def remap_env(env: dict, tree: Path, target: Path, *, home: Path | None = None) -> dict:
    """A copy of `env` for `cargo build --release` of `tree` into `target`:
    the path remaps of `remap_pairs` and no debug information
    (CARGO_PROFILE_RELEASE_DEBUG=0). RUSTFLAGS is dropped, because cargo
    ignores it when CARGO_ENCODED_RUSTFLAGS is set."""
    pairs = remap_pairs(tree, target, home=home, env=env)
    out = dict(env)
    # CARGO_ENCODED_RUSTFLAGS separates flags with 0x1f, so paths may hold spaces.
    out["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(
        f"--remap-path-prefix={src}={dst}" for src, dst in pairs
    )
    out.pop("RUSTFLAGS", None)
    out["CARGO_PROFILE_RELEASE_DEBUG"] = "0"
    return out


def build_env(tree: Path, env: dict | None = None) -> dict:
    """The environment for the build: `remap_env` for `tree` and its target
    folder, with the static C runtime flag put first in the same
    CARGO_ENCODED_RUSTFLAGS (cargo reads only one of the two variables), and
    the switch that would leave out the administrator manifest removed."""
    env = dict(os.environ if env is None else env)
    out = remap_env(env, tree, tree / TARGET_DIR)
    flags = [f for f in out["CARGO_ENCODED_RUSTFLAGS"].split("\x1f") if f]
    out["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(["-Ctarget-feature=+crt-static", *flags])
    out.pop("DS3SM_NO_ADMIN_MANIFEST", None)
    return out


def cargo_command() -> list[str]:
    return [
        "cargo", "build", "--release", "--locked",
        "--bin", BIN,
        "--target-dir", str(TARGET_DIR),
    ]


def built_paths(tree: Path) -> tuple[Path, Path]:
    """(exe, DLL) as cargo and the build script leave them."""
    release = tree / TARGET_DIR / "release"
    return release / f"{BIN}.exe", release / DLL


def build(tree: Path) -> None:
    cmd = cargo_command()
    print(f"$ {' '.join(cmd)}  (static C runtime, paths remapped, no debug info)", flush=True)
    try:
        code = subprocess.run(cmd, cwd=tree, env=build_env(tree)).returncode
    except FileNotFoundError:
        raise BuildError("cargo not found on PATH") from None
    if code != 0:
        raise BuildError(f"cargo build failed (exit code {code})")


# ---------------------------------------------------------------------------
# the exe's imports
# ---------------------------------------------------------------------------


def pe_imports(data: bytes) -> list[str]:
    """The DLL names a PE file imports, in table order: the import table,
    then the delay-load table (each name once). Raises BuildError for
    anything that is not a PE file."""
    try:
        if data[:2] != b"MZ":
            raise BuildError("not an exe (no MZ header)")
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe:pe + 4] != b"PE\0\0":
            raise BuildError("not an exe (no PE header)")
        coff = pe + 4
        nsections = struct.unpack_from("<H", data, coff + 2)[0]
        opt_size = struct.unpack_from("<H", data, coff + 16)[0]
        opt = coff + 20
        magic = struct.unpack_from("<H", data, opt)[0]
        if magic == 0x20B:
            dirs = opt + 112
        elif magic == 0x10B:
            dirs = opt + 96
        else:
            raise BuildError(f"unknown optional header 0x{magic:x}")
        ndirs = struct.unpack_from("<I", data, dirs - 4)[0]
        sections = []
        for i in range(nsections):
            s = opt + opt_size + 40 * i
            vsize, va, rawsize, rawptr = struct.unpack_from("<IIII", data, s + 8)
            sections.append((va, max(vsize, rawsize), rawptr))

        def offset(rva: int) -> int:
            for va, size, raw in sections:
                if va <= rva < va + size:
                    return rva - va + raw
            raise BuildError(f"address 0x{rva:x} is in no section")

        def cstr(rva: int) -> str:
            at = offset(rva)
            return data[at:data.index(b"\0", at)].decode("ascii", "replace")

        names: list[str] = []
        # (directory index, descriptor size, offset of the name's address)
        for index, size, name_at in ((1, 20, 12), (13, 32, 4)):
            if ndirs <= index:
                continue
            rva = struct.unpack_from("<I", data, dirs + 8 * index)[0]
            if not rva:
                continue
            at = offset(rva)
            while True:
                desc = data[at:at + size]
                if len(desc) < size or not any(desc):
                    break
                name = cstr(struct.unpack_from("<I", desc, name_at)[0])
                if name not in names:
                    names.append(name)
                at += size
        return names
    except (struct.error, ValueError) as e:
        raise BuildError(f"can't read the exe's import table: {e}") from None


def crt_imports(imports: list[str]) -> list[str]:
    """The imports that mean the C runtime is not static."""
    return [n for n in imports if n.lower().startswith(CRT_DLL_PREFIXES)]


# ---------------------------------------------------------------------------
# the zip
# ---------------------------------------------------------------------------


def plan(
    tree: Path, exe: Path, dll: Path, geo: Path | None, *, need_files: bool = True
) -> list[tuple[str, Path]]:
    """(name in the zip, source file) for every entry, sorted by name. With
    `need_files`, a missing source is an error."""
    geo = Path("<--geo>") if geo is None else geo
    entries = [(f"{TOP}/{BIN}.exe", exe), (f"{TOP}/{DLL}", dll)]
    entries += [(f"{TOP}/{name}", tree / src) for src, name in TEXT_FILES]
    entries += [(f"{TOP}/geo/{name}", geo / name) for name in GEO_FILES]
    entries.sort(key=lambda e: e[0])
    if need_files:
        missing = [str(src) for _, src in entries if not src.is_file()]
        if missing:
            raise BuildError("missing: " + "; ".join(missing))
    return entries


def text_entries(entries: list[tuple[str, Path]]) -> list[tuple[str, Path]]:
    """The entries that are this program's own text files (licence, notices)."""
    names = {f"{TOP}/{name}" for _, name in TEXT_FILES}
    return [(n, s) for n, s in entries if n in names]


def write_zip(entries: list[tuple[str, Path]], out: Path) -> None:
    """A deterministic zip: entries in the given order, fixed time and
    attributes, deflate at ZIP_LEVEL. Written beside `out`, then renamed."""
    tmp = out.with_name(out.name + ".part")
    out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(tmp, "w", zipfile.ZIP_DEFLATED, compresslevel=ZIP_LEVEL) as z:
        for name, src in entries:
            info = zipfile.ZipInfo(name, date_time=ZIP_TIME)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 0
            info.external_attr = 0
            big = src.stat().st_size >= zipfile.ZIP64_LIMIT
            with open(src, "rb") as f, z.open(info, "w", force_zip64=big) as w:
                while chunk := f.read(1 << 20):
                    w.write(chunk)
    os.replace(tmp, out)


def verify_zip(out: Path, expected: list[str]) -> list[tuple[str, int, int]]:
    """Open the zip again: its names must equal `expected` exactly and every
    entry must read back with its CRC. Returns (name, size, packed size)."""
    with zipfile.ZipFile(out) as z:
        names = z.namelist()
        if names != expected:
            raise BuildError(f"the zip holds {names}, expected {expected}")
        bad = z.testzip()
        if bad:
            raise BuildError(f"{bad} in the zip does not read back")
        return [(i.filename, i.file_size, i.compress_size) for i in z.infolist()]


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


def human(n: int) -> str:
    if n < 1024:
        return f"{n:,} B"
    if n < 1048576:
        return f"{n / 1024:,.1f} KiB ({n:,} B)"
    return f"{n / 1048576:,.2f} MiB ({n:,} B)"


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

# A further check of the exe's bytes and the planned entries, run after the
# import check and before anything is written; it raises BuildError to stop.
Check = Callable[[bytes, list[tuple[str, Path]]], None]


def release(
    tree: Path, geo: Path | None, out_dir: Path, *, exe: Path | None = None,
    dry_run: bool = False, check: Check | None = None,
) -> Path | None:
    """Build (unless `exe` is given; steam_api64.dll must lie beside it),
    check and pack. Returns the zip, or None for a dry run."""
    version = label(tree)
    exe_path, dll = (exe, exe.parent / DLL) if exe else built_paths(tree)
    out = out_dir / zip_name(version)

    if dry_run:
        entries = plan(tree, exe_path, dll, geo, need_files=False)
        print(f"version {version}")
        if exe is None:
            print(f"build   {' '.join(cargo_command())}  (in {tree})")
            print("        static C runtime, paths remapped, no debug info")
        print(f"zip     {out}")
        for name, src in entries:
            state = "" if src.is_file() else "   (not there yet)"
            print(f"  {name}  <-  {src}{state}")
        print("nothing built or written (--dry-run)")
        return None

    if geo is None:
        raise BuildError("--geo <folder> is required (the folder with the geo files)")
    plan(tree, exe_path, dll, geo, need_files=False)  # names checked before the build
    if exe is None:
        build(tree)
    entries = plan(tree, exe_path, dll, geo)

    data = exe_path.read_bytes()
    imports = pe_imports(data)
    print(f"imports of {exe_path.name}: {', '.join(imports)}")
    crt = crt_imports(imports)
    if crt:
        raise BuildError(
            f"{exe_path.name} imports the C runtime ({', '.join(crt)}): the static link failed"
        )
    if check is not None:
        check(data, entries)

    write_zip(entries, out)
    listing = verify_zip(out, [n for n, _ in entries])
    print(f"wrote {out}")
    for name, size, packed in listing:
        print(f"  {name:<42} {human(size)}  (packed {packed:,} B)")
    print(f"zip size {human(out.stat().st_size)}")
    print(f"SHA-256  {sha256(out)}")
    print(f"entries verified: {len(listing)}, the list matches the plan")
    return out


def add_common_args(p: argparse.ArgumentParser) -> None:
    p.add_argument("--geo", help="folder with the four geo files (required unless --dry-run)")
    p.add_argument("--dry-run", action="store_true", help="print the plan; no cargo, no zip")
    p.add_argument("--skip-build", action="store_true", help="don't run cargo; needs --exe")
    p.add_argument("--exe", help="a built ds3sm.exe to pack (steam_api64.dll beside it)")


def exe_arg(a: argparse.Namespace) -> Path | None:
    """The --exe path, with --skip-build and --exe required together."""
    if a.skip_build and not a.exe:
        raise BuildError("--skip-build needs --exe <path>")
    if a.exe and not a.skip_build:
        raise BuildError("--exe is only used with --skip-build")
    return Path(a.exe).resolve() if a.exe else None


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    add_common_args(p)
    p.add_argument("--out", help="folder for the zip (default: dist in the source tree)")
    p.add_argument("--tree", default=str(DEFAULT_TREE), help=argparse.SUPPRESS)
    return p


def main(argv: list[str] | None = None) -> int:
    a = build_parser().parse_args(argv)
    tree = Path(a.tree).resolve()
    try:
        exe = exe_arg(a)
        out_dir = Path(a.out).resolve() if a.out else tree / "dist"
        geo = Path(a.geo).resolve() if a.geo else None
        release(tree, geo, out_dir, exe=exe, dry_run=a.dry_run)
    except BuildError as e:
        print(f"ERROR: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
