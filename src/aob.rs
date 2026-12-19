//! AOB ("array of bytes") scanning: find a byte pattern in the game's code.
//!
//! # Why scan instead of hard-coding addresses
//!
//! Game patches move code and data around, so a fixed address like
//! `DarkSoulsIII.exe+4743AB0` breaks on the next update. The *instructions*
//! that use a global object change much less. So ds3sm searches the game's
//! module for a short, unique instruction sequence (with `??` wildcards for
//! the bytes that change, such as addresses) and reads the address out of
//! the instruction it finds. The patterns themselves live in
//! `ds3_layout.rs`.
//!
//! # RIP-relative addressing
//!
//! Most patterns start at an x64 instruction like `mov rbx, [rip+disp32]`
//! (`48 8B 1D xx xx xx xx`). The CPU computes the address as "the address of
//! the *next* instruction + disp32". So the global's address is
//! `instruction address + instruction length + disp32`, with disp32 a signed
//! 32-bit number stored little-endian inside the instruction.
//!
//! Everything here is pure (works on byte slices), so it is unit-tested
//! without a running game.

/// A parsed pattern: `Some(b)` must match byte `b`, `None` matches anything.
pub type Pattern = Vec<Option<u8>>;

/// Parse a pattern like `"48 8B 1D ?? ?? ?? 04"`. `?` and `??` are
/// wildcards. Returns an error naming the bad token.
pub fn parse(text: &str) -> Result<Pattern, String> {
    text.split_whitespace()
        .map(|tok| match tok {
            "?" | "??" => Ok(None),
            _ => u8::from_str_radix(tok, 16)
                .map(Some)
                .map_err(|_| format!("bad AOB token {tok:?} in {text:?}")),
        })
        .collect()
}

/// Whether `pat` matches `hay` starting at index `at` (false if it would
/// run past the end).
pub fn matches_at(hay: &[u8], at: usize, pat: &[Option<u8>]) -> bool {
    hay.len() >= at + pat.len()
        && pat
            .iter()
            .zip(&hay[at..])
            .all(|(p, b)| p.is_none_or(|want| want == *b))
}

/// Every offset in `hay` where `pat` matches.
// Speed-up: jump between occurrences of the pattern's first fixed byte
// (found with the fast `position` search) instead of testing every offset.
// The reader scans with `find_many`; this one is the tests' reference
// for it.
#[cfg(test)]
pub fn find_all(hay: &[u8], pat: &[Option<u8>]) -> Vec<usize> {
    let Some((anchor_i, anchor)) = pat.iter().enumerate().find_map(|(i, b)| b.map(|b| (i, b)))
    else {
        return Vec::new(); // an all-wildcard pattern matches nothing useful
    };
    let mut hits = Vec::new();
    let mut from = anchor_i;
    while let Some(rel) = hay
        .get(from..)
        .and_then(|s| s.iter().position(|&b| b == anchor))
    {
        let at = from + rel - anchor_i;
        if matches_at(hay, at, pat) {
            hits.push(at);
        }
        from += rel + 1;
    }
    hits
}

/// Every offset where each of `pats` matches, in one pass over `hay`
/// (`result[i]` for `pats[i]`, ascending, the same offsets as the tests'
/// `find_all`).
// Speed-up for the game's module (over 75 MB, five or more patterns at each
// attach): a byte count of `hay` first, then each pattern is anchored on its
// rarest fixed byte in this very image (not on its first byte, which is the
// very common 0x48 for most patterns), and one pass tests only the offsets
// where some pattern's anchor byte occurs.
pub fn find_many(hay: &[u8], pats: &[&[Option<u8>]]) -> Vec<Vec<usize>> {
    let mut hits = vec![Vec::new(); pats.len()];
    let mut count = [0u64; 256];
    for &b in hay {
        count[usize::from(b)] += 1;
    }
    // Anchor byte → (pattern, the anchor's index in it).
    let mut by_byte: Vec<Vec<(usize, usize)>> = vec![Vec::new(); 256];
    for (pi, pat) in pats.iter().enumerate() {
        // An all-wildcard pattern matches nothing useful, as in `find_all`.
        if let Some((ai, b)) = pat
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.map(|b| (i, b)))
            .min_by_key(|&(_, b)| count[usize::from(b)])
        {
            by_byte[usize::from(b)].push((pi, ai));
        }
    }
    let wanted: Vec<bool> = by_byte.iter().map(|v| !v.is_empty()).collect();
    for (i, &b) in hay.iter().enumerate() {
        if !wanted[usize::from(b)] {
            continue;
        }
        for &(pi, ai) in &by_byte[usize::from(b)] {
            if let Some(at) = i.checked_sub(ai)
                && matches_at(hay, at, pats[pi])
            {
                hits[pi].push(at);
            }
        }
    }
    hits
}

/// Resolve a RIP-relative operand. `instr_at` is the instruction's offset in
/// `hay`, `disp_at` the offset of its disp32 within the instruction, and
/// `instr_len` its length. Returns the target as an offset from the start of
/// `hay` (the module base), or `None` if the bytes run past the end.
pub fn rip_target(hay: &[u8], instr_at: usize, disp_at: usize, instr_len: usize) -> Option<usize> {
    let d = hay.get(instr_at + disp_at..instr_at + disp_at + 4)?;
    let disp = i32::from_le_bytes([d[0], d[1], d[2], d[3]]) as i64;
    let target = (instr_at + instr_len) as i64 + disp;
    usize::try_from(target).ok()
}

/// The global a `mov reg, [rip+disp32]` loads ([`rip_target`]), checked:
/// the ModRM byte (just before the disp32) must say RIP-relative (mod 00,
/// r/m 101, i.e. `modrm & 0xC7 == 0x05`; a pattern with a wildcard ModRM
/// could otherwise match a register or SIB form and be misread), and the
/// 8-byte pointer at the target must lie inside `hay` (the module image).
/// `None` if either check fails: the match is not a load of a global.
pub fn rip_global(hay: &[u8], instr_at: usize, disp_at: usize, instr_len: usize) -> Option<usize> {
    let modrm = *hay.get(instr_at.checked_add(disp_at)?.checked_sub(1)?)?;
    if modrm & 0xC7 != 0x05 {
        return None;
    }
    rip_target(hay, instr_at, disp_at, instr_len)
        .filter(|&t| t.checked_add(8).is_some_and(|e| e <= hay.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bytes_and_wildcards() {
        assert_eq!(
            parse("48 8B ?? ? 0f").unwrap(),
            vec![Some(0x48), Some(0x8B), None, None, Some(0x0F)]
        );
        assert!(parse("48 GG").is_err());
    }

    #[test]
    fn finds_patterns_with_wildcards() {
        let hay = [0x00, 0x48, 0x8B, 0x05, 0x11, 0x48, 0x8B, 0x0D, 0x22];
        let pat = parse("48 8B ?? ??").unwrap();
        assert_eq!(find_all(&hay, &pat), vec![1, 5]);
        assert_eq!(find_all(&hay, &parse("8B 0D").unwrap()), vec![6]);
        assert!(find_all(&hay, &parse("99").unwrap()).is_empty());
    }

    #[test]
    fn a_match_at_one_offset_never_runs_past_the_end() {
        let hay = [0x90, 0x48, 0x8B];
        assert!(matches_at(&hay, 1, &parse("48 ??").unwrap()));
        assert!(!matches_at(&hay, 0, &parse("48 ??").unwrap()));
        assert!(!matches_at(&hay, 2, &parse("8B ??").unwrap()));
    }

    #[test]
    fn leading_wildcards_are_handled() {
        let hay = [0xAA, 0x48, 0x8B];
        assert_eq!(find_all(&hay, &parse("?? 48 8B").unwrap()), vec![0]);
        // The anchor would sit before the start for a match at 0 - 1: none.
        assert_eq!(
            find_all(&hay, &parse("?? ?? 48").unwrap()),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn rip_relative_target_is_next_instruction_plus_disp() {
        // mov rbx, [rip+0x10] at offset 2: 48 8B 1D 10 00 00 00 -> 2 + 7 + 0x10
        let mut hay = vec![0u8; 2];
        hay.extend([0x48, 0x8B, 0x1D, 0x10, 0x00, 0x00, 0x00]);
        assert_eq!(rip_target(&hay, 2, 3, 7), Some(2 + 7 + 0x10));
        // Negative displacement: -4.
        let hay = [0x48, 0x8B, 0x1D, 0xFC, 0xFF, 0xFF, 0xFF, 0x90, 0x90, 0x90];
        assert_eq!(rip_target(&hay, 0, 3, 7), Some(3));
        assert_eq!(rip_target(&hay, 8, 3, 7), None);
    }

    #[test]
    fn one_pass_finds_what_each_pattern_finds_alone() {
        // A pseudo-random image (fixed seed) with plants of the patterns;
        // the random bytes add overlapping matches.
        let mut hay = Vec::with_capacity(1 << 16);
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..1 << 16 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // Mostly a few common bytes, as in code: many anchor candidates.
            hay.push([0x48, 0x8B, 0x05, 0x0D, 0x00, 0xC3, (x >> 32) as u8][(x % 7) as usize]);
        }
        let pats = [
            parse("48 8B 05 ?? ?? ?? ?? 48 85 C0").unwrap(),
            parse("48 8B ?? ?? ?? ?? 04 89 48 28 C3").unwrap(),
            parse("?? ?? 8B").unwrap(),
            parse("48 48").unwrap(),
            parse("?? ??").unwrap(),
            parse("EE").unwrap(),
        ];
        for (at, p) in [(100, 0), (5000, 1), (5020, 0), (60_000, 1), (65_530, 3)] {
            for (i, b) in pats[p].iter().enumerate() {
                if let (Some(b), Some(slot)) = (b, hay.get_mut(at + i)) {
                    *slot = *b;
                }
            }
        }
        let refs: Vec<&[Option<u8>]> = pats.iter().map(Vec::as_slice).collect();
        let many = find_many(&hay, &refs);
        for (p, got) in pats.iter().zip(&many) {
            assert_eq!(*got, find_all(&hay, p), "{p:?}");
        }
        assert!(many[0].contains(&100) && many[0].contains(&5020));
        assert!(many[1].contains(&5000) && many[1].contains(&60_000));
        assert!(many[4].is_empty());
        assert!(find_many(&[], &refs).iter().all(Vec::is_empty));
    }

    #[test]
    fn a_global_load_must_be_rip_relative_and_inside_the_module() {
        // mov rax,[rip+0x10] at 0: target 0x17, its 8 bytes end at 0x1F.
        let mut hay = vec![0u8; 0x20];
        hay[..7].copy_from_slice(&[0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]);
        assert_eq!(rip_global(&hay, 0, 3, 7), Some(0x17));
        // Every register with mod 00, r/m 101 is RIP-relative (rbx: 1D).
        hay[2] = 0x1D;
        assert_eq!(rip_global(&hay, 0, 3, 7), Some(0x17));
        // Not RIP-relative: mod 01 (disp8), r/m 100 (SIB), mod 11 (register).
        for modrm in [0x45, 0x04, 0xC0, 0x0C] {
            hay[2] = modrm;
            assert_eq!(rip_global(&hay, 0, 3, 7), None, "{modrm:#x}");
        }
        hay[2] = 0x05;
        // The pointer would end past the image, or start before it.
        hay[3] = 0x12;
        assert_eq!(rip_global(&hay, 0, 3, 7), None);
        hay[3..7].copy_from_slice(&(-8i32).to_le_bytes());
        assert_eq!(rip_global(&hay, 0, 3, 7), None);
        // A disp32 at the very start has no ModRM byte before it.
        assert_eq!(rip_global(&hay, 0, 0, 4), None);
    }
}
