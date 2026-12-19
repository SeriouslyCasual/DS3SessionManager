//! What kind of network a player's address is on, from three kinds of
//! evidence, each labelled for what it is (never more than it shows):
//!
//! 1. **Listed networks** (certain): the address is in a published list of
//!    VPN or datacenter ranges (X4BNet `lists_vpn`, MIT licence, files in
//!    `geo/`), or its ASN or network name is a known VPN, cloud or satellite
//!    network (`geo::net_kind`). A datacenter address is never a home
//!    connection, so the player is somewhere behind it.
//! 2. **Shared exit** (likely VPN): one address linked *exactly* (Steam's
//!    report or a session credential) to two or more different Steam IDs, in
//!    this run or an earlier one. A VPN exit does this, but so does a mobile
//!    carrier's shared address or one household, so the label says "shared".
//! 3. **Inflated ping** (likely VPN or detour): on a direct path, the lowest
//!    ping is far above what light in fiber needs for the database distance.
//!
//! Everything is offline: no address ever leaves this PC.

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::net::Ipv4Addr;
use std::path::Path;

use crate::model::SteamId;

// ---------------------------------------------------------------------------
// 1. Listed address ranges
// ---------------------------------------------------------------------------

/// A set of IPv4 ranges (from CIDR lines), merged and sorted for binary search.
#[derive(Debug, Default)]
pub struct Ranges {
    /// Inclusive `(first, last)` address pairs, sorted, non-overlapping.
    spans: Vec<(u32, u32)>,
}

impl Ranges {
    /// Parse one CIDR per line (`a.b.c.d/n` or a bare address); blank lines,
    /// `#` comments and IPv6 lines are skipped.
    pub fn parse(text: &str) -> Self {
        let mut spans: Vec<(u32, u32)> = text
            .lines()
            .filter_map(|l| {
                let l = l.split('#').next()?.trim();
                let (ip, len) = l.split_once('/').unwrap_or((l, "32"));
                let ip: Ipv4Addr = ip.trim().parse().ok()?;
                let len: u32 = len.trim().parse().ok().filter(|n| *n <= 32)?;
                let first = u32::from(ip) & mask(len);
                Some((first, first | !mask(len)))
            })
            .collect();
        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for (a, b) in spans {
            match merged.last_mut() {
                Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        Self { spans: merged }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading address list {}", path.display()))?;
        Ok(Self::parse(&text))
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let x = u32::from(ip);
        let i = self.spans.partition_point(|s| s.0 <= x);
        i > 0 && self.spans[i - 1].1 >= x
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }
}

fn mask(len: u32) -> u32 {
    if len == 0 { 0 } else { u32::MAX << (32 - len) }
}

/// The two published lists, each optional (missing files just switch it off).
#[derive(Debug, Default)]
pub struct NetLists {
    /// Known VPN networks only.
    pub vpn: Option<Ranges>,
    /// VPNs and datacenters ("not an eyeball network").
    pub datacenter: Option<Ranges>,
}

impl NetLists {
    pub fn in_vpn(&self, ip: Ipv4Addr) -> bool {
        self.vpn.as_ref().is_some_and(|r| r.contains(ip))
    }

    pub fn in_datacenter(&self, ip: Ipv4Addr) -> bool {
        self.datacenter.as_ref().is_some_and(|r| r.contains(ip))
    }
}

// ---------------------------------------------------------------------------
// 2. Shared exits, across runs
// ---------------------------------------------------------------------------

/// A new random-enough salt (SHA-256 of the time, the process and `seed`),
/// without a new dependency.
pub fn fresh_salt(seed: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    h.update(now.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(seed);
    h.finalize().to_vec()
}

/// The first 16 bytes of SHA-256(salt ‖ kind ‖ data).
fn salted_hash(salt: &[u8], kind: &[u8], data: &[u8]) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(kind);
    h.update(data);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    out
}

/// The salted hash of an address with `salt` ([`ExitIndex::ip_hash`] with
/// the index's salt).
pub fn ip_hash_with(salt: &[u8], ip: Ipv4Addr) -> [u8; 16] {
    salted_hash(salt, b"ip", &ip.octets())
}

/// A small local index (`runs/exit_index.sqlite`, git-ignored) of which
/// players each public address has carried, so a shared exit is noticed even
/// when the players were seen in different runs. It keeps only salted hashes
/// of addresses and Steam IDs, never the values; the salt is made once and
/// stays in the same file.
pub struct ExitIndex {
    conn: Connection,
    salt: Vec<u8>,
}

impl ExitIndex {
    pub fn open(path: &Path) -> Result<Self> {
        // The data folder may not have `runs/` yet (see `paths.rs`).
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening exit index {}", path.display()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS seen (ip_hash BLOB NOT NULL, sid_hash BLOB NOT NULL,
                 first_ns INTEGER NOT NULL, PRIMARY KEY (ip_hash, sid_hash));",
        )?;
        let salt: Option<Vec<u8>> = conn
            .query_row("SELECT value FROM meta WHERE key = 'salt'", [], |r| {
                r.get(0)
            })
            .ok();
        let salt = match salt {
            Some(s) => s,
            None => {
                let s = fresh_salt(path.to_string_lossy().as_bytes());
                conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('salt', ?1)",
                    params![s],
                )?;
                s
            }
        };
        Ok(Self { conn, salt })
    }

    fn hash(&self, kind: &[u8], data: &[u8]) -> [u8; 16] {
        salted_hash(&self.salt, kind, data)
    }

    /// The salted hash of an address, the same one this index stores. The
    /// player history keeps it (`history::IP_HASH`, address blocks) instead
    /// of the address: equal addresses give equal hashes on this PC, and the
    /// address can't be read back without trying every address with this
    /// file's salt.
    pub fn ip_hash(&self, ip: Ipv4Addr) -> [u8; 16] {
        ip_hash_with(&self.salt, ip)
    }

    /// This install's salt (made once, kept in this file). Run files use it
    /// for their address tokens (`Store::set_address_key`), so a token
    /// equals the address hash the player history keeps.
    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// Note that `ip` carried player `id`; return how many different players
    /// it has carried so far (this one included).
    pub fn record(&self, ip: Ipv4Addr, id: SteamId, t_ns: i128) -> Result<usize> {
        let ih = self.ip_hash(ip);
        let sh = self.hash(b"sid", &id.0.to_le_bytes());
        self.conn.execute(
            "INSERT OR IGNORE INTO seen (ip_hash, sid_hash, first_ns) VALUES (?1, ?2, ?3)",
            params![&ih[..], &sh[..], t_ns as i64],
        )?;
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM seen WHERE ip_hash = ?1",
            params![&ih[..]],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }
}

/// Players an address must carry to count as a shared exit.
pub const SHARED_EXIT_PLAYERS: usize = 2;

// ---------------------------------------------------------------------------
// 3. Inflated ping
// ---------------------------------------------------------------------------

/// The lowest ping must exceed the fiber bound by this factor...
pub const INFLATED_RATIO: f64 = 3.0;
/// ...and by this many ms. E5 (19 home-connection peers): median inflation
/// 2.05, interquartile range 1.81–2.41; the most inflated ordinary paths
/// were short ones at 2.8–3.6 times, about 20–32 ms over their bound. Both
/// conditions together keep those out while a far player behind a nearby
/// exit (or a long detour) still shows.
pub const INFLATED_EXCESS_MS: f64 = 40.0;
/// Samples needed before the lowest ping is trusted.
pub const INFLATED_MIN_SAMPLES: usize = 20;

/// Whether a direct path's lowest ping is far above the fiber bound for the
/// database distance (`bound_ms`): the address is probably not where the
/// player is (a VPN exit), or the route makes a long detour.
pub fn inflated(min_ms: f64, bound_ms: f64, samples: usize) -> bool {
    samples >= INFLATED_MIN_SAMPLES
        && bound_ms > 0.5
        && min_ms > INFLATED_RATIO * bound_ms
        && min_ms - bound_ms > INFLATED_EXCESS_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_parse_merge_and_match() {
        let r = Ranges::parse(
            "# comment\n203.0.113.0/24\n203.0.114.0/24 # adjacent, merged\n\n2001:db8::/32\n198.51.100.7\nbad/99\n",
        );
        assert_eq!(r.len(), 2, "two /24s merge; IPv6 and bad lines skipped");
        assert!(r.contains("203.0.113.0".parse().unwrap()));
        assert!(r.contains("203.0.114.255".parse().unwrap()));
        assert!(!r.contains("203.0.115.0".parse().unwrap()));
        assert!(r.contains("198.51.100.7".parse().unwrap()));
        assert!(!r.contains("198.51.100.8".parse().unwrap()));
        assert!(!Ranges::parse("").contains("1.2.3.4".parse().unwrap()));
        assert!(Ranges::parse("0.0.0.0/0").contains("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn exit_index_counts_distinct_players_across_opens() {
        let dir = std::env::temp_dir().join(format!("ds3sm-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("exit_index.sqlite");
        let _ = std::fs::remove_file(&path);
        let ip: Ipv4Addr = "203.0.113.9".parse().unwrap();
        {
            let x = ExitIndex::open(&path).unwrap();
            assert_eq!(x.record(ip, SteamId(1), 1).unwrap(), 1);
            assert_eq!(x.record(ip, SteamId(1), 2).unwrap(), 1, "same player twice");
        }
        // A later run (new open, same salt) sees the earlier player.
        let x = ExitIndex::open(&path).unwrap();
        assert_eq!(x.record(ip, SteamId(2), 3).unwrap(), 2);
        assert_eq!(
            x.record("198.51.100.1".parse().unwrap(), SteamId(2), 4)
                .unwrap(),
            1
        );
        // Only hashes are stored.
        let raw: Vec<u8> = x
            .conn
            .query_row("SELECT ip_hash FROM seen LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw.len(), 16);
        assert!(!raw.windows(4).any(|w| w == ip.octets()));
        // `ip_hash` is the stored hash, stable across opens, and differs
        // per address.
        let stored: Vec<Vec<u8>> = x
            .conn
            .prepare("SELECT DISTINCT ip_hash FROM seen")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(stored.contains(&x.ip_hash(ip).to_vec()));
        assert_ne!(x.ip_hash(ip), x.ip_hash("198.51.100.1".parse().unwrap()));
        drop(x);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inflated_needs_both_ratio_and_excess() {
        // E5's most inflated ordinary short path: 3.6 times, 32 ms over. Not flagged.
        assert!(!inflated(45.0, 12.5, 100));
        // A typical long path: 2 times. Not flagged.
        assert!(!inflated(100.0, 50.0, 100));
        // A far player behind a nearby exit: 120 ms against a 10 ms bound.
        assert!(inflated(120.0, 10.0, 100));
        // Too few samples, or no usable bound.
        assert!(!inflated(120.0, 10.0, 5));
        assert!(!inflated(120.0, 0.2, 100));
    }
}
