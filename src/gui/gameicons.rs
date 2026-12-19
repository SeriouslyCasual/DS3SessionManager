//! The game's own item pictures (`game` feature): weapons, armour, rings
//! and covenant items drawn with the picture Dark Souls III itself shows.
//!
//! # Where the pictures come from
//!
//! From the installed game's files on disk, read at run time, and only
//! from there: never from the game's memory. Nothing is written anywhere,
//! and no picture is part of the program or of this repository; without an
//! installed game there are none. `ds3_icons.tsv` holds only numbers: which
//! of the game's picture files shows which item ([`number`]).
//!
//! The game folder is the folder of the running `DarkSoulsIII.exe` (found
//! by name in Windows' process list; the process is opened only to ask for
//! its path). A picture is read like this:
//!
//! - an unpacked install (the user ran an unpacker) has the file loose, at
//!   `menu\knowledge\menu_knowledge_NNNNN.tpf.dcx`: that is tried first;
//! - otherwise it is in the archive `Data1.bdt`, whose index `Data1.bhd` is
//!   opened with the game's public RSA key, once per run and only when the
//!   first archive picture is wanted; the index is cut down to the 1,196
//!   picture entries at once ([`index`]);
//! - the file's encrypted parts are decrypted (AES-128, own code, with the
//!   key the index gives), the DCX container is inflated, the TPF's one
//!   texture (a 512 × 512 BC7 DDS) is decoded and shrunk to 64 × 64.
//!
//! Every file is treated as untrusted: each read is bounds-checked, and
//! short or odd data gives "no picture", never a crash.
//!
//! # Cost
//!
//! Measured on a release build: the RSA step 153 ms, once per run; each
//! picture 1.7 ms (BC7 1.25 ms, inflate 0.28 ms, shrinking 0.18 ms). All of
//! it runs on one thread of its own (`gui-gameicons`), in Windows'
//! background mode (lowest CPU, disk and memory priority), which sleeps
//! until a picture is asked for. At most 400 pictures are kept, 16 KiB
//! each.
//!
//! # When there is no picture
//!
//! The game isn't running, its files can't be read, or an item has no
//! picture: [`texture`] gives `None` and the caller keeps drawing its own
//! outline icon. A missing picture is not tried again in the same run; a
//! game that wasn't running is looked for again, at most every 5 seconds.
//! [`status`] says which case it is, for the Settings page.

use crate::itemnames::{ID_MASK, Kind};
use eframe::egui;
use num_bigint::BigUint;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

// ---------------------------------------------------------------------------
// Item to picture number
// ---------------------------------------------------------------------------

/// One line of `ds3_icons.tsv`: kind, item id, picture, picture for a
/// female character (armour only, when it differs).
type Row = (Kind, u32, u16, Option<u16>);

fn parse_line(line: &str) -> Option<Row> {
    let mut f = line.split('\t');
    let kind = Kind::from_tag(f.next()?.trim())?;
    let id = f.next()?.trim().parse().ok()?;
    let icon = f.next()?.trim().parse().ok()?;
    let female = match f.next() {
        Some(s) => Some(s.trim().parse().ok()?),
        None => None,
    };
    f.next().is_none().then_some((kind, id, icon, female))
}

/// The lines that are not comments or blank.
fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
}

fn rows() -> &'static [Row] {
    static ROWS: OnceLock<Vec<Row>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let mut rows: Vec<Row> = data_lines(include_str!("ds3_icons.tsv"))
            .filter_map(parse_line)
            .collect();
        rows.sort_by_key(|r| (r.0, r.1));
        rows.dedup_by_key(|r| (r.0, r.1));
        rows
    })
}

fn row(kind: Kind, id: u32) -> Option<&'static Row> {
    let rows = rows();
    rows.binary_search_by_key(&(kind, id), |r| (r.0, r.1))
        .ok()
        .and_then(|i| rows.get(i))
}

/// The picture number of an item, if the game has one. Weapons: `id` may
/// carry the upgrade level in its last two digits and an infusion in the
/// hundreds; tried in order: the id itself (a few special weapons have a
/// line per form), id - level, then id - id % 10000.
pub fn number(kind: Kind, id: u32, female: bool) -> Option<u16> {
    let id = id & ID_MASK;
    let found = match kind {
        Kind::Weapon => row(kind, id)
            .or_else(|| row(kind, id - id % 100))
            .or_else(|| row(kind, id - id % 10_000)),
        _ => row(kind, id),
    }?;
    Some(found.3.filter(|_| female).unwrap_or(found.2))
}

/// The covenant's own item (a ring row): code 1..=9 as `game::covenant_name`
/// lists them.
pub fn covenant_number(code: u8) -> Option<u16> {
    let ring = match code {
        1 => 10000, // Blade of the Darkmoon
        2 => 10040, // Warriors of Sunlight
        3 => 10050, // Mound-makers
        4 => 10090, // Spears of the Church
        5 => 10080, // Rosaria's Fingers
        6 => 10020, // Watchdogs of Farron
        7 => 10030, // Aldrich Faithful
        8 => 10060, // Way of Blue
        9 => 10070, // Blue Sentinels
        _ => return None,
    };
    number(Kind::Ring, ring, false)
}

// ---------------------------------------------------------------------------
// The game's file formats: pure functions over bytes
// ---------------------------------------------------------------------------

/// The modulus of the game's public RSA key for `Data1.bhd`, big-endian.
const RSA_N: [u8; 256] = [
    0xd3, 0x98, 0x6a, 0xc9, 0xba, 0x16, 0xfe, 0xa6, 0x5a, 0x27, 0x71, 0x81, 0x20, 0x00, 0x45, 0x56,
    0xdd, 0x57, 0xd5, 0xa6, 0xb4, 0xfe, 0xc2, 0x88, 0x36, 0x49, 0x6f, 0xa6, 0x44, 0xd1, 0x0b, 0xee,
    0x58, 0xb5, 0xbc, 0x6f, 0xa7, 0x5f, 0x0b, 0x33, 0x58, 0x0d, 0xea, 0x08, 0xd3, 0x81, 0x22, 0x62,
    0x3d, 0x48, 0x1d, 0x95, 0xa3, 0x1b, 0xa6, 0xd5, 0x5a, 0xeb, 0xa3, 0x33, 0xbe, 0x29, 0x44, 0x93,
    0xad, 0x1a, 0x1f, 0x25, 0x55, 0x12, 0x1b, 0x45, 0x5b, 0x2f, 0x87, 0xcd, 0x46, 0x77, 0xc5, 0x14,
    0x26, 0xea, 0xbf, 0xf6, 0xaa, 0xc2, 0xb7, 0xf3, 0x05, 0xe7, 0x76, 0x01, 0x14, 0xe4, 0x92, 0x13,
    0xda, 0x3a, 0xc1, 0x5d, 0x97, 0x19, 0x7d, 0x80, 0xc2, 0x91, 0x49, 0x23, 0xb0, 0x65, 0x64, 0x62,
    0xa8, 0xc1, 0x34, 0xa7, 0xe9, 0xf9, 0xce, 0x63, 0x96, 0x73, 0x70, 0x6e, 0x27, 0x94, 0x8a, 0x15,
    0x93, 0x48, 0x43, 0xbe, 0x0c, 0x0f, 0x27, 0x69, 0xa0, 0x82, 0xcd, 0x90, 0xf7, 0x7b, 0xba, 0xca,
    0x84, 0x34, 0x32, 0x2c, 0x29, 0x29, 0x76, 0xc1, 0xa6, 0xba, 0xa0, 0x6f, 0x97, 0x4d, 0x8e, 0xbb,
    0xb4, 0x1e, 0x7a, 0x16, 0xcf, 0x3e, 0x7a, 0x3b, 0xf2, 0x63, 0x98, 0xb3, 0x65, 0xe4, 0x3f, 0xa3,
    0x46, 0xa9, 0xb1, 0x45, 0x19, 0x0c, 0x1a, 0xb3, 0x0c, 0xb2, 0xc9, 0x79, 0x50, 0xdb, 0x73, 0x75,
    0xe5, 0x96, 0x85, 0x19, 0x14, 0x51, 0xd3, 0x16, 0x23, 0xad, 0x7e, 0x0b, 0x49, 0xee, 0x8e, 0x27,
    0xc3, 0x31, 0xfd, 0x99, 0x1e, 0x73, 0x4a, 0x3b, 0x2f, 0x6f, 0x02, 0x83, 0x00, 0x93, 0x99, 0xc0,
    0xf6, 0xc0, 0xef, 0x13, 0x10, 0x04, 0xc4, 0x01, 0x46, 0xdb, 0x57, 0xed, 0x52, 0xbb, 0xdb, 0xaa,
    0xdb, 0xec, 0x10, 0xc6, 0x09, 0xec, 0x02, 0x9f, 0xb1, 0xce, 0x19, 0xfd, 0xa2, 0x0f, 0x61, 0x9b,
];
/// The key's public exponent.
const RSA_E: u32 = 0x0B7E_5B49;

/// Largest `Data1.bhd` read (the real one is far smaller).
const MAX_INDEX: u64 = 64 << 20;
/// Largest picture file read, as stored (the real ones are about 100 KiB).
const MAX_FILE: u32 = 1 << 20;
/// Largest inflated picture file (the real ones are about 260 KiB).
const MAX_INFLATED: usize = 2 << 20;
/// Most AES ranges accepted for one file.
const MAX_RANGES: usize = 1024;
/// Bytes of one file header in the index.
const FILE_HEADER: usize = 40;
/// The side of a shown picture.
const SIDE: usize = 64;
/// Picture numbers the game's file names allow.
const NUMBERS: std::ops::RangeInclusive<u16> = 1..=9999;
/// BC7_UNORM in DXGI's numbering.
const DXGI_BC7: u32 = 98;

fn bytes<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}
fn u32_le(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_le_bytes)
}
fn i32_le(b: &[u8], at: usize) -> Option<i32> {
    bytes(b, at).map(i32::from_le_bytes)
}
fn i64_le(b: &[u8], at: usize) -> Option<i64> {
    bytes(b, at).map(i64::from_le_bytes)
}
fn u32_be(b: &[u8], at: usize) -> Option<u32> {
    bytes(b, at).map(u32::from_be_bytes)
}
/// A non-negative 32-bit field as a length or offset.
fn len_le(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(i32_le(b, at)?).ok()
}

/// The archive's hash of a file path: case-insensitive, `/` separators.
fn name_hash(path: &str) -> u32 {
    path.bytes().fold(0u32, |h, c| {
        let c = if c == b'\\' { b'/' } else { c };
        h.wrapping_mul(37)
            .wrapping_add(u32::from(c.to_ascii_lowercase()))
    })
}

/// The archive path of picture `number`.
fn icon_path(number: u16) -> String {
    format!("/menu/knowledge/menu_knowledge_{number:05}.tpf.dcx")
}

/// The hash of every possible picture path, to its number.
fn icon_hashes() -> HashMap<u32, u16> {
    NUMBERS.map(|n| (name_hash(&icon_path(n)), n)).collect()
}

/// Raw RSA with the public key, no padding: each `block`-byte big-endian
/// piece becomes `piece^e mod n`, written back as `block - 1` bytes. A
/// trailing partial piece is dropped.
fn rsa_open(raw: &[u8], n: &[u8], e: u32, block: usize) -> Vec<u8> {
    let (n, e) = (BigUint::from_bytes_be(n), BigUint::from(e));
    let out_block = block.saturating_sub(1);
    let mut out = Vec::with_capacity(raw.len());
    // modpow panics on a zero modulus.
    if block == 0 || n == BigUint::ZERO {
        return out;
    }
    for piece in raw.chunks_exact(block) {
        let m = BigUint::from_bytes_be(piece).modpow(&e, &n).to_bytes_be();
        // A result wider than the output block only comes from data that
        // was never encrypted with this key; its low bytes keep the length.
        let m = m.get(m.len().saturating_sub(out_block)..).unwrap_or(&[]);
        out.resize(out.len() + out_block - m.len(), 0);
        out.extend_from_slice(m);
    }
    out
}

/// Where one file is in `Data1.bdt`, and how its encrypted parts are
/// opened.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    offset: u64,
    padded: u32,
    key: Option<Key>,
}

/// The AES-128 key of one file and its encrypted byte ranges, relative to
/// the file.
type Key = ([u8; 16], Vec<(u32, u32)>);

/// The entries of an opened `Data1.bhd` (a BHD5 index) that `wanted` gives
/// a number, by that number. `None` when the index itself is malformed; an
/// odd entry is only skipped.
fn index(plain: &[u8], wanted: impl Fn(u32) -> Option<u16>) -> Option<HashMap<u16, Entry>> {
    if plain.get(..4)? != b"BHD5" || *plain.get(4)? != 0xFF {
        return None;
    }
    let buckets = len_le(plain, 0x10)?;
    let at = len_le(plain, 0x14)?;
    let mut out = HashMap::new();
    for i in 0..buckets {
        let bucket = at.checked_add(i.checked_mul(8)?)?;
        let count = len_le(plain, bucket)?;
        let first = len_le(plain, bucket.checked_add(4)?)?;
        for j in 0..count {
            let h = first.checked_add(j.checked_mul(FILE_HEADER)?)?;
            let head = plain.get(h..h.checked_add(FILE_HEADER)?)?;
            let Some(number) = wanted(u32_le(head, 0)?) else {
                continue;
            };
            if let Some(e) = entry(plain, head)
                && !out.contains_key(&number)
            {
                out.insert(number, e);
            }
        }
    }
    Some(out)
}

/// One file header of the index, with its AES block.
fn entry(plain: &[u8], head: &[u8]) -> Option<Entry> {
    let padded = u32::try_from(i32_le(head, 4)?).ok()?;
    let offset = u64::try_from(i64_le(head, 8)?).ok()?;
    if padded == 0 || padded > MAX_FILE {
        return None;
    }
    let aes = i64_le(head, 24)?;
    let key = if aes == 0 {
        None
    } else {
        let at = usize::try_from(aes).ok()?;
        let key: [u8; 16] = bytes(plain, at)?;
        let count = len_le(plain, at.checked_add(16)?)?;
        if count > MAX_RANGES {
            return None;
        }
        let mut ranges = Vec::with_capacity(count);
        for r in 0..count {
            let p = at.checked_add(20)?.checked_add(r.checked_mul(16)?)?;
            let (start, end) = (i64_le(plain, p)?, i64_le(plain, p.checked_add(8)?)?);
            if start < 0 || end <= start {
                continue;
            }
            let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(end)) else {
                continue;
            };
            ranges.push((start, end));
        }
        Some((key, ranges))
    };
    Some(Entry {
        offset,
        padded,
        key,
    })
}

// AES-128 decryption (FIPS-197), enough for the archive's ECB blocks.

const fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1B } else { 0 };
        b >>= 1;
    }
    r
}

/// The S-box, generated from its definition rather than typed in.
const fn make_sbox() -> [u8; 256] {
    let mut s = [0u8; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        // p walks the field multiplying by 3, q by its inverse.
        p = p ^ (p << 1) ^ if p & 0x80 != 0 { 0x1B } else { 0 };
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        s[p as usize] = x ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s[0] = 0x63;
    s
}

const fn invert(s: &[u8; 256]) -> [u8; 256] {
    let mut inv = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        inv[s[i] as usize] = i as u8;
        i += 1;
    }
    inv
}

const fn times(m: u8) -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = gmul(i as u8, m);
        i += 1;
    }
    t
}

const SBOX: [u8; 256] = make_sbox();
const INV_SBOX: [u8; 256] = invert(&SBOX);
const M9: [u8; 256] = times(9);
const M11: [u8; 256] = times(11);
const M13: [u8; 256] = times(13);
const M14: [u8; 256] = times(14);

type RoundKeys = [[u8; 16]; 11];

fn expand(key: &[u8; 16]) -> RoundKeys {
    let mut rk = [[0u8; 16]; 11];
    rk[0] = *key;
    let mut rcon = 1u8;
    for r in 1..11 {
        let prev = rk[r - 1];
        let s = |i: usize| SBOX[usize::from(prev[i])];
        let t = [s(13) ^ rcon, s(14), s(15), s(12)];
        rcon = gmul(rcon, 2);
        let mut next = [0u8; 16];
        for i in 0..16 {
            let w = if i < 4 { t[i] } else { next[i - 4] };
            next[i] = prev[i] ^ w;
        }
        rk[r] = next;
    }
    rk
}

fn decrypt_block(rk: &RoundKeys, block: &mut [u8; 16]) {
    let mut s = *block;
    for (x, k) in s.iter_mut().zip(&rk[10]) {
        *x ^= k;
    }
    for r in (0..10).rev() {
        let t = s;
        // Inverse ShiftRows.
        s = [
            t[0], t[13], t[10], t[7], t[4], t[1], t[14], t[11], t[8], t[5], t[2], t[15], t[12],
            t[9], t[6], t[3],
        ];
        for (x, k) in s.iter_mut().zip(&rk[r]) {
            *x = INV_SBOX[usize::from(*x)] ^ k;
        }
        if r > 0 {
            // Inverse MixColumns.
            for c in s.as_chunks_mut::<4>().0 {
                let [a, b, cc, d] = c.map(usize::from);
                *c = [
                    M14[a] ^ M11[b] ^ M13[cc] ^ M9[d],
                    M9[a] ^ M14[b] ^ M11[cc] ^ M13[d],
                    M13[a] ^ M9[b] ^ M14[cc] ^ M11[d],
                    M11[a] ^ M13[b] ^ M9[cc] ^ M14[d],
                ];
            }
        }
    }
    *block = s;
}

/// Decrypt a file's encrypted ranges in place (AES-128-ECB). `None` when a
/// range lies outside the file.
fn decrypt(file: &mut [u8], key: &[u8; 16], ranges: &[(u32, u32)]) -> Option<()> {
    let rk = expand(key);
    for &(start, end) in ranges {
        let part = file.get_mut(usize::try_from(start).ok()?..usize::try_from(end).ok()?)?;
        for block in part.as_chunks_mut::<16>().0 {
            decrypt_block(&rk, block);
        }
    }
    Some(())
}

/// The inflated contents of a DCX container (big-endian header, zlib).
fn undcx(data: &[u8]) -> Option<Vec<u8>> {
    if data.get(..4)? != b"DCX\0" || data.get(0x28..0x2C)? != b"DFLT" {
        return None;
    }
    let size = usize::try_from(u32_be(data, 0x20)?).ok()?;
    let stream = data.get(0x4C..0x4C_usize.checked_add(size)?)?;
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(stream, MAX_INFLATED).ok()
}

/// The first texture's bytes in a TPF (a DDS file).
fn first_texture(tpf: &[u8]) -> Option<&[u8]> {
    if tpf.get(..4)? != b"TPF\0" || len_le(tpf, 8)? == 0 {
        return None;
    }
    let at = usize::try_from(u32_le(tpf, 0x10)?).ok()?;
    let size = len_le(tpf, 0x14)?;
    tpf.get(at..at.checked_add(size)?)
}

/// Largest texture side decoded (the real ones are 512).
const MAX_SIDE: usize = 1024;

/// Decode a square BC7 DDS into `rgba` (straight alpha); its side.
fn decode_bc7_into(dds: &[u8], rgba: &mut Vec<u8>) -> Option<usize> {
    if dds.get(..4)? != b"DDS " || dds.get(84..88)? != b"DX10" || u32_le(dds, 128)? != DXGI_BC7 {
        return None;
    }
    let side = usize::try_from(u32_le(dds, 12)?).ok()?;
    if u32_le(dds, 16)? as usize != side
        || side == 0
        || !side.is_multiple_of(SIDE)
        || side > MAX_SIDE
    {
        return None;
    }
    // BC7 stores 16 bytes per 4 × 4 pixels: one byte per pixel.
    let data = dds.get(148..148 + side * side)?;
    let (pitch, across) = (side * 4, side / 4);
    rgba.clear();
    rgba.resize(side * side * 4, 0);
    for (i, block) in data.as_chunks::<16>().0.iter().enumerate() {
        let (bx, by) = (i % across, i / across);
        let dst = rgba.get_mut(by * 4 * pitch + bx * 16..)?;
        bcdec_rs::bc7(block, dst, pitch);
    }
    Some(side)
}

/// Decode a square BC7 DDS: its side and its RGBA pixels.
#[cfg(test)]
fn decode_bc7(dds: &[u8]) -> Option<(usize, Vec<u8>)> {
    let mut rgba = Vec::new();
    decode_bc7_into(dds, &mut rgba).map(|side| (side, rgba))
}

/// Box-filter a square straight-alpha RGBA picture to 64 × 64. Colour is
/// weighted by alpha, so transparent pixels don't darken the edges. Odd
/// input (a side that isn't a multiple of 64 or is over 1024, too few
/// bytes) gives a transparent picture.
fn shrink(side: usize, rgba: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; SIDE * SIDE * 4];
    let f = side / SIDE;
    // The side cap also keeps the sums below within u32.
    if f == 0 || !side.is_multiple_of(SIDE) || side > MAX_SIDE || rgba.len() < side * side * 4 {
        return out;
    }
    for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % SIDE, i / SIDE);
        let mut acc = [0u32; 4];
        for yy in 0..f {
            let at = ((y * f + yy) * side + x * f) * 4;
            let Some(row) = rgba.get(at..at + f * 4) else {
                continue;
            };
            for p in row.as_chunks::<4>().0 {
                let a = u32::from(p[3]);
                acc[0] += u32::from(p[0]) * a;
                acc[1] += u32::from(p[1]) * a;
                acc[2] += u32::from(p[2]) * a;
                acc[3] += a;
            }
        }
        let n = (f * f) as u32;
        let colour = |c: u32| c.checked_div(acc[3]).map(|v| v as u8);
        if let (Some(r), Some(g), Some(b)) = (colour(acc[0]), colour(acc[1]), colour(acc[2])) {
            *px = [r, g, b, (acc[3] / n) as u8];
        }
    }
    out
}

/// A picture file (a DCX) to 64 × 64 RGBA; `rgba` is a reused buffer.
fn picture(dcx: &[u8], rgba: &mut Vec<u8>) -> Option<Vec<u8>> {
    let tpf = undcx(dcx)?;
    let side = decode_bc7_into(first_texture(&tpf)?, rgba)?;
    Some(shrink(side, rgba))
}

// ---------------------------------------------------------------------------
// Reading from the installed game
// ---------------------------------------------------------------------------

/// How often a game that wasn't running is looked for again.
const LOOK_AGAIN: Duration = Duration::from_secs(5);
const NO_GAME: &str = "Dark Souls III is not running";
const UNREADABLE: &str = "The game's files could not be read";

/// What the reader made of one number.
enum Got {
    /// The pixels, and the status they bring.
    Picture(Vec<u8>, Option<Status>),
    /// No picture; with a reason when the game's files as a whole failed.
    Missing(Option<&'static str>),
    NoGame,
}

#[derive(Default)]
enum Archive {
    #[default]
    Unopened,
    Open {
        bdt: File,
        entries: HashMap<u16, Entry>,
    },
    Broken,
}

/// The install a reader read from: the game folder and the size and time
/// of its archive index. Another of either (a patch, a start from another
/// library) means the offsets read before are wrong.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Install {
    folder: PathBuf,
    index: Option<(u64, Option<SystemTime>)>,
}

impl Install {
    fn of(folder: PathBuf) -> Self {
        let index = std::fs::metadata(folder.join("Data1.bhd"))
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        Self { folder, index }
    }
}

/// Whether what was read from `had` must be dropped now that `found` runs.
/// A game no longer running keeps the install it had.
fn stale(had: Option<&Install>, found: Option<&Install>) -> bool {
    matches!((had, found), (Some(h), Some(f)) if h != f)
}

/// The worker's reader: the install once found, the archive once opened,
/// and two buffers reused for every picture.
#[derive(Default)]
struct Reader {
    game: Option<Install>,
    looked: Option<Instant>,
    archive: Archive,
    /// Set when the install changed: pictures missing before are asked
    /// again.
    reset: bool,
    file: Vec<u8>,
    rgba: Vec<u8>,
}

/// Read a whole file of at most `cap` bytes into `buf`.
fn read_capped(path: &Path, cap: u64, buf: &mut Vec<u8>) -> Option<()> {
    let f = File::open(path).ok()?;
    if f.metadata().ok()?.len() > cap {
        return None;
    }
    buf.clear();
    f.take(cap + 1).read_to_end(buf).ok()?;
    (buf.len() as u64 <= cap).then_some(())
}

/// The folder of the running game's exe. The process list gives its id by
/// name; the process is opened only to ask for its path.
fn running_game() -> Option<PathBuf> {
    let pid = crate::win::find_process(crate::win::DS3_EXE)?;
    let exe = crate::borderless::exe_path(pid)?;
    Some(Path::new(&exe).parent()?.to_path_buf())
}

fn open_archive(game: &Path) -> Option<(File, HashMap<u16, Entry>)> {
    let bdt = File::open(game.join("Data1.bdt")).ok()?;
    let mut raw = Vec::new();
    read_capped(&game.join("Data1.bhd"), MAX_INDEX, &mut raw)?;
    let plain = rsa_open(&raw, &RSA_N, RSA_E, RSA_N.len());
    let hashes = icon_hashes();
    let entries = index(&plain, |h| hashes.get(&h).copied())?;
    Some((bdt, entries))
}

impl Reader {
    /// Let the two buffers go (they grow again with the next picture).
    fn release(&mut self) {
        self.file = Vec::new();
        self.rgba = Vec::new();
    }

    /// The game folder, looked up again at most every [`LOOK_AGAIN`]; a
    /// changed install drops the opened archive.
    fn game_folder(&mut self) -> Option<PathBuf> {
        if self.looked.is_none_or(|t| t.elapsed() >= LOOK_AGAIN) {
            self.looked = Some(Instant::now());
            let found = running_game().map(Install::of);
            if stale(self.game.as_ref(), found.as_ref()) {
                self.archive = Archive::Unopened;
                self.reset = true;
            }
            if found.is_some() {
                self.game = found;
            }
        }
        self.game.as_ref().map(|g| g.folder.clone())
    }

    fn load(&mut self, number: u16) -> Got {
        let Some(game) = self.game_folder() else {
            return Got::NoGame;
        };
        if let Some(px) = self.loose(&game, number) {
            return Got::Picture(px, Some(Status::Loose));
        }
        match self.archived(&game, number) {
            Some(px) => Got::Picture(px, Some(Status::Archive)),
            None if matches!(self.archive, Archive::Broken) => Got::Missing(Some(UNREADABLE)),
            None => Got::Missing(None),
        }
    }

    /// From an unpacked install: the file as it is, a plain DCX.
    fn loose(&mut self, game: &Path, number: u16) -> Option<Vec<u8>> {
        let rel = icon_path(number);
        let path = game.join(rel.trim_start_matches('/'));
        read_capped(&path, u64::from(MAX_FILE), &mut self.file)?;
        picture(&self.file, &mut self.rgba)
    }

    fn archived(&mut self, game: &Path, number: u16) -> Option<Vec<u8>> {
        if matches!(self.archive, Archive::Unopened) {
            self.archive = match open_archive(game) {
                Some((bdt, entries)) => Archive::Open { bdt, entries },
                None => Archive::Broken,
            };
        }
        let Archive::Open { bdt, entries } = &mut self.archive else {
            return None;
        };
        let e = entries.get(&number)?;
        self.file.clear();
        self.file.resize(usize::try_from(e.padded).ok()?, 0);
        bdt.seek(SeekFrom::Start(e.offset)).ok()?;
        bdt.read_exact(&mut self.file).ok()?;
        if let Some((key, ranges)) = &e.key {
            decrypt(&mut self.file, key, ranges)?;
        }
        // A hash shared with an unrelated file shows here: no DCX.
        picture(&self.file, &mut self.rgba)
    }
}

// ---------------------------------------------------------------------------
// The loader: what the window calls
// ---------------------------------------------------------------------------

/// For the Settings page's status line.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Status {
    Off,
    Waiting,
    Loose,
    Archive,
    NotFound(&'static str),
}

/// Ready pictures kept at most; past it all are dropped and reload when
/// drawn again.
const MAX_READY: usize = 400;

enum Slot {
    Asked,
    Ready(egui::TextureHandle),
    Missing,
}

struct Store {
    enabled: bool,
    status: Status,
    slots: HashMap<u16, Slot>,
    /// Bumped by every change of the settings, so a picture made for the
    /// settings before is not stored.
    generation: u64,
    worker: Option<Sender<u16>>,
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| {
        Mutex::new(Store {
            enabled: false,
            status: Status::Off,
            slots: HashMap::new(),
            generation: 0,
            worker: None,
        })
    })
}

/// Switch the pictures on or off. Cheap when nothing changes; a change
/// drops every picture made so far.
pub fn configure(enabled: bool) {
    let mut s = super::lock(store());
    if s.enabled == enabled {
        return;
    }
    s.enabled = enabled;
    s.generation += 1;
    s.slots.clear();
    s.status = if enabled {
        Status::Waiting
    } else {
        Status::Off
    };
    if !enabled {
        // The worker ends, and with it its reader (archive, index and
        // buffers); the next picture asked for starts a new one.
        s.worker = None;
    }
}

pub fn status() -> Status {
    super::lock(store()).status.clone()
}

/// The picture for `number`, if it is ready. Asks the loader for it
/// otherwise (once) and returns None; the loader calls
/// `ctx.request_repaint()` when it is ready. None forever if off, missing
/// or unreadable.
pub fn texture(ctx: &egui::Context, number: u16) -> Option<egui::TextureHandle> {
    if !NUMBERS.contains(&number) {
        return None;
    }
    let mut s = super::lock(store());
    if !s.enabled {
        return None;
    }
    match s.slots.get(&number) {
        Some(Slot::Ready(t)) => return Some(t.clone()),
        Some(_) => return None,
        None => {}
    }
    if s.worker.is_none() {
        s.worker = start(ctx);
    }
    let asked = s.worker.as_ref().is_some_and(|w| w.send(number).is_ok());
    s.slots
        .insert(number, if asked { Slot::Asked } else { Slot::Missing });
    None
}

fn start(ctx: &egui::Context) -> Option<Sender<u16>> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("gui-gameicons".into())
        .spawn(move || work(&ctx, &rx))
        .ok()?;
    Some(tx)
}

/// The worker: sleeps in `recv` until a number is asked for.
fn work(ctx: &egui::Context, rx: &Receiver<u16>) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: changes only this thread's own scheduling priority, through
    // the pseudo-handle of the current thread (never closed); a failure
    // leaves the normal priority, which is harmless.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    let mut reader = Reader::default();
    loop {
        let number = match rx.try_recv() {
            Ok(number) => number,
            Err(TryRecvError::Disconnected) => return,
            // Nothing more asked for: the buffers are let go while it
            // sleeps (about 2 MiB after the first picture).
            Err(TryRecvError::Empty) => {
                reader.release();
                match rx.recv() {
                    Ok(number) => number,
                    Err(_) => return,
                }
            }
        };
        let generation = {
            let s = super::lock(store());
            // Dropped by a change of settings since it was asked, or asked
            // twice: nothing to do.
            if !s.enabled || !matches!(s.slots.get(&number), Some(Slot::Asked)) {
                continue;
            }
            s.generation
        };
        let got = reader.load(number);
        if std::mem::take(&mut reader.reset) {
            forget_missing(ctx, generation);
        }
        deliver(ctx, number, generation, got);
    }
}

/// Drop the pictures marked missing, so they are asked again from a
/// changed install.
fn forget_missing(ctx: &egui::Context, generation: u64) {
    let mut s = super::lock(store());
    if s.generation != generation {
        return;
    }
    s.slots.retain(|_, v| !matches!(v, Slot::Missing));
    drop(s);
    ctx.request_repaint();
}

/// Store what the reader made, unless the settings changed meanwhile.
fn deliver(ctx: &egui::Context, number: u16, generation: u64, got: Got) {
    let current =
        |s: &Store| s.generation == generation && matches!(s.slots.get(&number), Some(Slot::Asked));
    match got {
        Got::Picture(rgba, from) => {
            // Made outside the store's lock: egui takes its own.
            let image = egui::ColorImage::from_rgba_unmultiplied([SIDE, SIDE], &rgba);
            let tex = ctx.load_texture(
                format!("game-icon-{number}"),
                image,
                // Shown at a third of its size: mip levels keep it smooth.
                egui::TextureOptions {
                    mipmap_mode: Some(egui::TextureFilter::Linear),
                    ..egui::TextureOptions::LINEAR
                },
            );
            let mut s = super::lock(store());
            if !current(&s) {
                return;
            }
            let ready = s
                .slots
                .values()
                .filter(|v| matches!(v, Slot::Ready(_)))
                .count();
            if ready >= MAX_READY {
                s.slots.retain(|_, v| !matches!(v, Slot::Ready(_)));
            }
            s.slots.insert(number, Slot::Ready(tex));
            if let Some(from) = from {
                s.status = from;
            }
            drop(s);
            ctx.request_repaint();
        }
        Got::Missing(reason) => {
            let mut s = super::lock(store());
            if !current(&s) {
                return;
            }
            s.slots.insert(number, Slot::Missing);
            if let Some(r) = reason
                && !matches!(s.status, Status::Loose | Status::Archive)
            {
                s.status = Status::NotFound(r);
            }
        }
        Got::NoGame => {
            let mut s = super::lock(store());
            if !current(&s) {
                return;
            }
            // Removed, not marked missing: asked again once the game runs.
            s.slots.remove(&number);
            s.status = Status::NotFound(NO_GAME);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigUint;

    /// Deterministic noise for the garbage tests.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    fn dds(side: u32, format: u32, data: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 148];
        d[..4].copy_from_slice(b"DDS ");
        d[12..16].copy_from_slice(&side.to_le_bytes());
        d[16..20].copy_from_slice(&side.to_le_bytes());
        d[84..88].copy_from_slice(b"DX10");
        d[128..132].copy_from_slice(&format.to_le_bytes());
        d.extend_from_slice(data);
        d
    }

    fn tpf(texture: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; 0x40];
        t[..4].copy_from_slice(b"TPF\0");
        t[8..12].copy_from_slice(&1i32.to_le_bytes());
        t[0x10..0x14].copy_from_slice(&0x40u32.to_le_bytes());
        t[0x14..0x18].copy_from_slice(&(texture.len() as i32).to_le_bytes());
        t.extend_from_slice(texture);
        t
    }

    fn dcx(inner: &[u8]) -> Vec<u8> {
        let z = miniz_oxide::deflate::compress_to_vec_zlib(inner, 6);
        let mut d = vec![0u8; 0x4C];
        d[..4].copy_from_slice(b"DCX\0");
        d[0x1C..0x20].copy_from_slice(&(inner.len() as u32).to_be_bytes());
        d[0x20..0x24].copy_from_slice(&(z.len() as u32).to_be_bytes());
        d[0x28..0x2C].copy_from_slice(b"DFLT");
        d.extend_from_slice(&z);
        d
    }

    /// A 64 × 64 BC7 DDS of zero blocks inside a TPF inside a DCX.
    fn chain() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let d = dds(64, DXGI_BC7, &[0u8; 64 * 64]);
        let t = tpf(&d);
        (dcx(&t), t, d)
    }

    #[test]
    fn every_line_of_the_embedded_table_parses() {
        let text = include_str!("ds3_icons.tsv");
        let lines: Vec<&str> = data_lines(text).collect();
        assert!(lines.len() > 800, "{} lines", lines.len());
        for l in &lines {
            assert!(parse_line(l).is_some(), "bad line {l:?}");
        }
        assert_eq!(rows().len(), lines.len(), "a repeated (kind, id)");
    }

    #[test]
    fn items_map_to_their_picture() {
        assert_eq!(number(Kind::Weapon, 1_000_000, false), Some(1001));
        // Level 10, and with an infusion (Heavy, 100) that has no line.
        assert_eq!(number(Kind::Weapon, 2_060_010, false), Some(1018));
        assert_eq!(number(Kind::Weapon, 2_060_105, false), Some(1018));
        // A special weapon with a line per form keeps its own.
        assert_eq!(number(Kind::Weapon, 890_010, false), Some(201));
        assert_eq!(number(Kind::Ring, 10000, false), Some(5131));
        assert_eq!(number(Kind::Ring, 0x2000_0000 | 10000, false), Some(5131));
        assert_eq!(number(Kind::Armor, 28_501_000, false), Some(3463));
        assert_eq!(number(Kind::Armor, 28_501_000, true), Some(3500));
        // Unknown items, and a kind the table doesn't hold.
        assert_eq!(number(Kind::Weapon, 3, false), None);
        assert_eq!(number(Kind::Good, 10000, false), None);
    }

    #[test]
    fn covenants_map_to_their_ring_picture() {
        assert_eq!(covenant_number(1), Some(5131));
        assert_eq!(covenant_number(5), Some(5130));
        assert_eq!(covenant_number(9), Some(5138));
        assert_eq!(covenant_number(0), None);
        assert_eq!(covenant_number(10), None);
        assert!((1..=9).all(|c| covenant_number(c).is_some()));
    }

    #[test]
    fn the_hash_is_case_and_separator_blind() {
        assert_eq!(name_hash(""), 0);
        assert_eq!(name_hash("/a"), u32::from(b'/') * 37 + u32::from(b'a'));
        assert_eq!(name_hash("/MENU/X.dcx"), name_hash("/menu/x.DCX"));
        assert_eq!(name_hash("\\menu\\x"), name_hash("/menu/x"));
        assert_eq!(icon_path(7), "/menu/knowledge/menu_knowledge_00007.tpf.dcx");
        assert_eq!(icon_hashes().len(), 9999);
    }

    #[test]
    fn rsa_opens_what_the_private_key_closed() {
        // A tiny key: two primes just under 2^32, an 8-byte modulus.
        let (p, q) = (
            BigUint::from(4_294_967_291u64),
            BigUint::from(4_294_967_279u64),
        );
        let n = &p * &q;
        let phi = (&p - 1u32) * (&q - 1u32);
        let e = 65_537u32;
        let d = BigUint::from(e).modinv(&phi).unwrap();
        let plain: Vec<u8> = (0u8..21).collect();
        let mut closed = Vec::new();
        for piece in plain.chunks(7) {
            let c = BigUint::from_bytes_be(piece).modpow(&d, &n).to_bytes_be();
            closed.resize(closed.len() + 8 - c.len(), 0);
            closed.extend_from_slice(&c);
        }
        let n = n.to_bytes_be();
        assert_eq!(rsa_open(&closed, &n, e, 8), plain);
        // A trailing partial block is dropped; nothing in, nothing out.
        closed.push(1);
        assert_eq!(rsa_open(&closed, &n, e, 8), plain);
        assert!(rsa_open(&[], &n, e, 8).is_empty());
        assert!(rsa_open(&closed, &n, e, 0).is_empty());
    }

    #[test]
    fn aes_matches_the_fips_197_vector() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let mut b = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        decrypt_block(&expand(&key), &mut b);
        let want: [u8; 16] = std::array::from_fn(|i| (i as u8) * 0x11);
        assert_eq!(b, want);
        // The same through `decrypt`, on a range of a larger file.
        let mut file = vec![0xAAu8; 48];
        file[16..32].copy_from_slice(&[
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ]);
        decrypt(&mut file, &key, &[(16, 32)]).unwrap();
        assert_eq!(file[16..32], want);
        assert!(file[..16].iter().chain(&file[32..]).all(|&x| x == 0xAA));
        assert!(decrypt(&mut file, &key, &[(32, 64)]).is_none());
        assert_eq!(SBOX[0x53], 0xED);
        assert_eq!(INV_SBOX[0xED], 0x53);
    }

    /// An index with two buckets: picture 12 with an AES block, picture 34
    /// without, and an unrelated file.
    fn bhd() -> Vec<u8> {
        let mut b = vec![0u8; 0x18];
        b[..4].copy_from_slice(b"BHD5");
        b[4] = 0xFF;
        b[0x10..0x14].copy_from_slice(&2i32.to_le_bytes());
        b[0x14..0x18].copy_from_slice(&0x18i32.to_le_bytes());
        let heads = 0x28;
        let aes = heads + 3 * FILE_HEADER;
        for (count, first) in [(2i32, heads), (1, heads + 2 * FILE_HEADER)] {
            b.extend(count.to_le_bytes());
            b.extend((first as i32).to_le_bytes());
        }
        let head = |hash: u32, padded: i32, offset: i64, aes: i64| {
            let mut h = Vec::new();
            h.extend(hash.to_le_bytes());
            h.extend(padded.to_le_bytes());
            h.extend(offset.to_le_bytes());
            h.extend(0i64.to_le_bytes());
            h.extend(aes.to_le_bytes());
            h.extend(i64::from(padded).to_le_bytes());
            h
        };
        b.extend(head(111, 0x100, 0x1000, aes as i64));
        b.extend(head(999, 0x80, 0x2000, 0));
        b.extend(head(222, 0x40, 0x3000, 0));
        b.extend([7u8; 16]);
        b.extend(3i32.to_le_bytes());
        for (s, e) in [(0i64, 0x20i64), (-1, 0x10), (0x40, 0x40)] {
            b.extend(s.to_le_bytes());
            b.extend(e.to_le_bytes());
        }
        b
    }

    fn wanted(h: u32) -> Option<u16> {
        match h {
            111 => Some(12),
            222 => Some(34),
            _ => None,
        }
    }

    #[test]
    fn the_index_keeps_only_wanted_entries() {
        let map = index(&bhd(), wanted).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(
            map[&12],
            Entry {
                offset: 0x1000,
                padded: 0x100,
                key: Some(([7; 16], vec![(0, 0x20)])),
            }
        );
        assert_eq!(
            map[&34],
            Entry {
                offset: 0x3000,
                padded: 0x40,
                key: None,
            }
        );
        // An oversized entry is skipped, the rest kept.
        let mut b = bhd();
        let padded_at = 0x28 + 2 * FILE_HEADER + 4;
        b[padded_at..padded_at + 4].copy_from_slice(&((MAX_FILE + 1) as i32).to_le_bytes());
        assert_eq!(index(&b, wanted).unwrap().len(), 1);
        // Not an index.
        let mut b = bhd();
        b[4] = 0;
        assert!(index(&b, wanted).is_none());
    }

    #[test]
    fn the_containers_unwrap_to_a_decoded_picture() {
        let (z, t, d) = chain();
        assert_eq!(undcx(&z).unwrap(), t);
        assert_eq!(first_texture(&t).unwrap(), &d[..]);
        let (side, rgba) = decode_bc7(&d).unwrap();
        assert_eq!((side, rgba.len()), (64, 64 * 64 * 4));
        let mut buf = Vec::new();
        assert_eq!(picture(&z, &mut buf).unwrap().len(), 64 * 64 * 4);
    }

    #[test]
    fn odd_textures_are_refused() {
        assert!(decode_bc7(&dds(64, 71, &[0; 64 * 64])).is_none());
        assert!(decode_bc7(&dds(32, DXGI_BC7, &[0; 32 * 32])).is_none());
        assert!(decode_bc7(&dds(2048, DXGI_BC7, &[0; 16])).is_none());
        assert!(decode_bc7(&dds(128, DXGI_BC7, &[0; 64 * 64])).is_none());
        let mut d = dds(64, DXGI_BC7, &[0; 64 * 64]);
        d[16..20].copy_from_slice(&128u32.to_le_bytes());
        assert!(decode_bc7(&d).is_none());
    }

    #[test]
    fn random_bc7_blocks_decode_without_panic() {
        for seed in 0..8 {
            let d = dds(128, DXGI_BC7, &noise(seed, 128 * 128));
            assert_eq!(decode_bc7(&d).unwrap().1.len(), 128 * 128 * 4);
        }
    }

    #[test]
    fn shrinking_weights_colour_by_alpha() {
        // 128 × 128: the left half opaque red; at (64..66, 0..2) one green
        // pixel among three transparent ones; the rest transparent.
        let side = 128;
        let mut rgba = vec![0u8; side * side * 4];
        for y in 0..side {
            for x in 0..64 {
                rgba[(y * side + x) * 4..][..4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        rgba[(64) * 4..][..4].copy_from_slice(&[0, 200, 0, 252]);
        let out = shrink(side, &rgba);
        assert_eq!(out.len(), 64 * 64 * 4);
        assert_eq!(out[..4], [255, 0, 0, 255]);
        assert_eq!(out[(64 * 63 + 31) * 4..][..4], [255, 0, 0, 255]);
        assert_eq!(out[32 * 4..][..4], [0, 200, 0, 63]);
        assert_eq!(out[33 * 4..][..4], [0, 0, 0, 0]);
        // 64 is copied as it is; odd input gives a transparent picture.
        assert_eq!(shrink(64, &out), out);
        assert!(shrink(100, &rgba).iter().all(|&b| b == 0));
        assert!(shrink(128, &rgba[..10]).iter().all(|&b| b == 0));
    }

    #[test]
    fn short_or_garbage_bytes_never_panic() {
        let (z, t, d) = chain();
        let b = bhd();
        let mut buf = Vec::new();
        // Every cut of a good file is refused.
        for n in 0..z.len() {
            assert!(undcx(&z[..n]).is_none(), "dcx cut at {n}");
        }
        for n in 0..t.len() {
            assert!(first_texture(&t[..n]).is_none(), "tpf cut at {n}");
        }
        for n in 0..d.len() {
            assert!(decode_bc7(&d[..n]).is_none(), "dds cut at {n}");
        }
        for n in 0..b.len() {
            let _ = index(&b[..n], wanted);
        }
        // Noise, alone and behind each magic.
        for seed in 0..200 {
            let junk = noise(seed, (seed as usize * 37) % 600);
            for magic in [&b""[..], b"DCX\0", b"TPF\0", b"DDS ", b"BHD5\xFF"] {
                let mut x = magic.to_vec();
                x.extend_from_slice(&junk);
                let _ = undcx(&x);
                let _ = first_texture(&x);
                let _ = decode_bc7(&x);
                let _ = index(&x, |h| Some(h as u16));
                let _ = picture(&x, &mut buf);
                let _ = shrink(64, &x);
                let mut y = x.clone();
                let _ = decrypt(&mut y, &[0; 16], &[(0, u32::MAX), (5, 37)]);
            }
            let _ = rsa_open(&junk, &[0xFF, 0xFF, 0xFF, 0xFB], 3, 4);
        }
        // Huge counts and offsets in an otherwise valid index.
        let mut x = b.clone();
        x[0x10..0x14].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(index(&x, wanted).is_none());
        let mut x = b.clone();
        x[0x14..0x18].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(index(&x, wanted).is_none());
    }

    #[test]
    fn a_changed_install_drops_what_was_read() {
        let at = |folder: &str, size: u64, secs: u64| Install {
            folder: PathBuf::from(folder),
            index: Some((
                size,
                Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
            )),
        };
        let a = at(r"C:\Steam\DS3\Game", 100, 1);
        // Nothing read yet, or the game gone: nothing to drop.
        assert!(!stale(None, Some(&a)));
        assert!(!stale(Some(&a), None));
        assert!(!stale(Some(&a), Some(&a.clone())));
        // A patch (another size or time), another library.
        assert!(stale(Some(&a), Some(&at(r"C:\Steam\DS3\Game", 101, 1))));
        assert!(stale(Some(&a), Some(&at(r"C:\Steam\DS3\Game", 100, 2))));
        assert!(stale(Some(&a), Some(&at(r"D:\Games\DS3\Game", 100, 1))));
        // An index that can no longer be read counts as changed too.
        let gone = Install {
            index: None,
            ..a.clone()
        };
        assert!(stale(Some(&a), Some(&gone)));
    }

    /// Needs an installed game at the usual Steam path; skipped otherwise.
    /// Reads the archive (not the loose files) and prints the times.
    #[test]
    #[ignore]
    fn real_install() {
        let game = Path::new(r"C:\Program Files (x86)\Steam\steamapps\common\DARK SOULS III\Game");
        if !game.join("Data1.bhd").exists() {
            return;
        }
        let mut r = Reader::default();
        let t = Instant::now();
        let (bdt, entries) = open_archive(game).expect("archive");
        println!(
            "index: {} picture entries in {:.1} ms",
            entries.len(),
            t.elapsed().as_secs_f64() * 1000.0
        );
        r.archive = Archive::Open { bdt, entries };
        for n in [1001, 1018, 5131] {
            let t = Instant::now();
            let px = r.archived(game, n).expect("picture");
            println!("picture {n}: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(px.len(), 64 * 64 * 4);
            assert!(px.as_chunks::<4>().0.iter().any(|p| p[3] != 0));
        }
    }
}
