//! Player history and the local block list, kept across runs in one local
//! database (`runs/players.sqlite` by default).
//!
//! # What it keeps
//!
//! - `player`: per Steam ID, first and last seen, and how many Steam
//!   sessions the monitor has seen with them ("times met").
//! - `seen`: every value seen for a player, with first/last time and a
//!   count, by kind: `steam_name` and `place` (country and region).
//! - `block`: the local block list. A player on it is treated exactly like
//!   a player blocked on Steam (firewall enforcement, `B` flag), without
//!   blocking them on Steam. Managed with `ds3sm block`.
//!
//! The monitor writes one row per new session and one per new value, never
//! per poll, so the file stays small. Nothing here is ever exported.

use crate::model::SteamId;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

/// Kinds of value kept in `seen`.
pub const STEAM_NAME: &str = "steam_name";
pub const PLACE: &str = "place";

/// What was known about a player before the current session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prior {
    /// Sessions seen before this one.
    pub times_met: i64,
    pub last_seen_ns: i128,
    /// Other Steam names, most recent first.
    pub steam_names: Vec<String>,
}

/// One `seen` row: (kind, value, first seen ns, last seen ns, count).
pub type SeenRow = (String, String, i128, i128, i64);

/// One entry of the local block list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub steam_id: SteamId,
    pub note: String,
    pub added_ns: i128,
}

pub struct History {
    conn: Connection,
    /// The block list, cached; reloaded by [`History::reload_blocks`] so a
    /// `ds3sm block` run during a monitor run takes effect within seconds.
    blocks: HashMap<SteamId, Block>,
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening player history {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 2000;
             CREATE TABLE IF NOT EXISTS player (
                 steam_id INTEGER PRIMARY KEY,
                 first_seen_ns INTEGER NOT NULL,
                 last_seen_ns INTEGER NOT NULL,
                 times_met INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS seen (
                 steam_id INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 value TEXT NOT NULL,
                 first_seen_ns INTEGER NOT NULL,
                 last_seen_ns INTEGER NOT NULL,
                 count INTEGER NOT NULL,
                 PRIMARY KEY (steam_id, kind, value)
             );
             CREATE INDEX IF NOT EXISTS seen_by_value ON seen (kind, value);
             CREATE TABLE IF NOT EXISTS block (
                 steam_id INTEGER PRIMARY KEY,
                 note TEXT NOT NULL,
                 added_ns INTEGER NOT NULL
             );",
        )?;
        let mut h = Self {
            conn,
            blocks: HashMap::new(),
        };
        h.reload_blocks()?;
        Ok(h)
    }

    /// A new Steam session with `id` started: count it and return what was
    /// known before (None for a first meeting).
    pub fn begin_session(&self, id: SteamId, t: i128) -> Result<Option<Prior>> {
        let prior = self.prior(id)?;
        self.conn.execute(
            "INSERT INTO player VALUES (?1, ?2, ?2, 1)
             ON CONFLICT (steam_id) DO UPDATE SET last_seen_ns = ?2, times_met = times_met + 1",
            params![id.0 as i64, t as i64],
        )?;
        Ok(prior)
    }

    /// What is known about `id` (None if never met).
    pub fn prior(&self, id: SteamId) -> Result<Option<Prior>> {
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT times_met, last_seen_ns FROM player WHERE steam_id = ?1",
                [id.0 as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((times_met, last)) = row else {
            return Ok(None);
        };
        Ok(Some(Prior {
            times_met,
            last_seen_ns: last as i128,
            steam_names: self.values(id, STEAM_NAME)?,
        }))
    }

    /// Every value of one kind seen for `id`, most recent first.
    pub fn values(&self, id: SteamId, kind: &str) -> Result<Vec<String>> {
        let mut q = self.conn.prepare(
            "SELECT value FROM seen WHERE steam_id = ?1 AND kind = ?2 ORDER BY last_seen_ns DESC",
        )?;
        let v = q
            .query_map(params![id.0 as i64, kind], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(v)
    }

    /// Record a value seen for `id` (insert, or bump its last time and count).
    pub fn note(&self, id: SteamId, kind: &str, value: &str, t: i128) -> Result<()> {
        if value.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO seen VALUES (?1, ?2, ?3, ?4, ?4, 1)
             ON CONFLICT (steam_id, kind, value) DO UPDATE SET last_seen_ns = ?4, count = count + 1",
            params![id.0 as i64, kind, value, t as i64],
        )?;
        Ok(())
    }

    /// Re-read the block list from the file.
    pub fn reload_blocks(&mut self) -> Result<()> {
        self.blocks = self
            .block_list()?
            .into_iter()
            .map(|b| (b.steam_id, b))
            .collect();
        Ok(())
    }

    /// The cached entry for `id`, if it is on the local block list.
    pub fn blocked(&self, id: SteamId) -> Option<&Block> {
        self.blocks.get(&id)
    }

    pub fn block_list(&self) -> Result<Vec<Block>> {
        let mut q = self
            .conn
            .prepare("SELECT steam_id, note, added_ns FROM block ORDER BY added_ns")?;
        let v = q
            .query_map([], |r| {
                Ok(Block {
                    steam_id: SteamId(r.get::<_, i64>(0)? as u64),
                    note: r.get(1)?,
                    added_ns: r.get::<_, i64>(2)? as i128,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Add (or update the note of) a block. Returns false if it was already
    /// there.
    pub fn add_block(&mut self, id: SteamId, note: &str, t: i128) -> Result<bool> {
        self.reload_blocks()?;
        let new = !self.blocks.contains_key(&id);
        if new {
            self.conn.execute(
                "INSERT INTO block VALUES (?1, ?2, ?3)",
                params![id.0 as i64, note, t as i64],
            )?;
        } else if !note.is_empty() {
            self.conn.execute(
                "UPDATE block SET note = ?2 WHERE steam_id = ?1",
                params![id.0 as i64, note],
            )?;
        }
        self.reload_blocks()?;
        Ok(new)
    }

    /// Remove a block. Returns false if there was none.
    pub fn remove_block(&mut self, id: SteamId) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM block WHERE steam_id = ?1", [id.0 as i64])?;
        self.reload_blocks()?;
        Ok(n > 0)
    }

    /// Resolve what the user typed to Steam IDs: a SteamID64, else Steam names
    /// seen before (exact, case-insensitive; else a substring match).
    pub fn find(&self, who: &str) -> Result<Vec<SteamId>> {
        if let Ok(n) = who.parse::<u64>()
            && n > 76_561_197_960_265_728
        {
            return Ok(vec![SteamId(n)]);
        }
        // The name kinds searched (constants, so safe to put in the SQL).
        let kinds = format!("'{STEAM_NAME}'");
        let run = |cond: &str, arg: String| -> Result<Vec<SteamId>> {
            let mut q = self.conn.prepare(&format!(
                "SELECT DISTINCT steam_id FROM seen WHERE kind IN ({kinds}) AND {cond}
                 ORDER BY steam_id"
            ))?;
            let v = q
                .query_map(params![arg], |r| Ok(SteamId(r.get::<_, i64>(0)? as u64)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(v)
        };
        let exact = run("lower(value) = lower(?1)", who.to_string())?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        run("value LIKE ?1", format!("%{who}%"))
    }

    /// Exactly one player for `who`, or an error listing the candidates.
    pub fn find_one(&self, who: &str) -> Result<SteamId> {
        let ids = self.find(who)?;
        match ids.as_slice() {
            [id] => Ok(*id),
            [] => bail!("no player matches {who:?} (give a SteamID64, or a name seen before)"),
            many => {
                let list: Vec<String> = many
                    .iter()
                    .map(|id| {
                        let names = self.values(*id, STEAM_NAME).unwrap_or_default();
                        format!("{id} ({})", names.join(", "))
                    })
                    .collect();
                bail!(
                    "{who:?} matches several players; use the SteamID64:\n  {}",
                    list.join("\n  ")
                )
            }
        }
    }

    /// Every (kind, value, first, last, count) for `id`, for `ds3sm player`.
    pub fn all_seen(&self, id: SteamId) -> Result<Vec<SeenRow>> {
        let mut q = self.conn.prepare(
            "SELECT kind, value, first_seen_ns, last_seen_ns, count FROM seen WHERE steam_id = ?1
             ORDER BY kind, last_seen_ns DESC",
        )?;
        let v = q
            .query_map([id.0 as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, i64>(2)? as i128,
                    r.get::<_, i64>(3)? as i128,
                    r.get(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }
}

/// A Unix time in ns as a UTC date, `YYYY-MM-DD` (civil-from-days).
pub fn date(t_ns: i128) -> String {
    let days = (t_ns / 1_000_000_000).div_euclid(86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The line the monitor shows for a returning player.
pub fn prior_line(name: &str, p: &Prior, current_steam_name: Option<&str>) -> String {
    let mut s = format!(
        "{name}: met before {}x, last {}",
        p.times_met,
        date(p.last_seen_ns)
    );
    let other: Vec<&str> = p
        .steam_names
        .iter()
        .map(String::as_str)
        .filter(|n| Some(*n) != current_steam_name)
        .take(4)
        .collect();
    if !other.is_empty() {
        s.push_str(&format!("; also known as {}", other.join(", ")));
    }
    s
}

// ---------------------------------------------------------------------------
// `ds3sm block` and `ds3sm player`
// ---------------------------------------------------------------------------

/// `ds3sm block ...`
#[derive(clap::Subcommand, Clone, Debug)]
pub enum BlockCmd {
    /// Add a player (SteamID64, or a Steam name seen before).
    Add {
        who: String,
        /// Why (shown in the monitor).
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Remove a player from the list.
    Remove { who: String },
    /// Show the list.
    List,
}

/// Where the history lives unless `--players-db` says otherwise.
pub const DEFAULT_PATH: &str = "runs/players.sqlite";

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

fn label(h: &History, id: SteamId) -> String {
    let names = h.values(id, STEAM_NAME).unwrap_or_default();
    match names.first() {
        Some(n) => format!("{id} ({n})"),
        None => id.to_string(),
    }
}

pub fn run_block(cmd: BlockCmd, path: &Path) -> Result<()> {
    let mut h = History::open(path)?;
    match cmd {
        BlockCmd::Add { who, note } => {
            let id = h.find_one(&who)?;
            if h.add_block(id, &note, now_ns())? {
                println!(
                    "blocked {}; a running monitor enforces it within a few seconds",
                    label(&h, id)
                );
            } else {
                println!(
                    "{} was already on the list (note updated if given)",
                    label(&h, id)
                );
            }
        }
        BlockCmd::Remove { who } => {
            let id = h.find_one(&who)?;
            if h.remove_block(id)? {
                println!("removed {}", label(&h, id));
            } else {
                println!("{} isn't on the list", label(&h, id));
            }
        }
        BlockCmd::List => {
            let list = h.block_list()?;
            if list.is_empty() {
                println!("local block list is empty");
            }
            for b in list {
                println!(
                    "{}  added {}  {}",
                    label(&h, b.steam_id),
                    date(b.added_ns),
                    b.note
                );
            }
        }
    }
    Ok(())
}

pub fn run_player(who: &str, path: &Path) -> Result<()> {
    let h = History::open(path)?;
    let id = h.find_one(who)?;
    match h.prior(id)? {
        Some(p) => println!("{id}: met {}x, last {}", p.times_met, date(p.last_seen_ns)),
        None => println!("{id}: never met in a monitor run"),
    }
    if let Some(b) = h.blocked(id) {
        println!(
            "  BLOCKED (local list) since {}: {}",
            date(b.added_ns),
            b.note
        );
    }
    for (kind, value, first, last, count) in h.all_seen(id)? {
        // Only the kinds this build records are printed.
        if kind != STEAM_NAME && kind != PLACE {
            continue;
        }
        println!(
            "  {kind:<10} {value:<32} {} .. {}  ({count}x)",
            date(first),
            date(last)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> (std::path::PathBuf, History) {
        let dir = std::env::temp_dir().join(format!("ds3sm-hist-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("players.sqlite");
        let h = History::open(&p).unwrap();
        (dir, h)
    }

    const A: SteamId = SteamId(76561198000000001);
    const B: SteamId = SteamId(76561198000000002);

    #[test]
    fn sessions_are_counted_and_prior_is_returned() {
        let (dir, h) = tmp("prior");
        assert_eq!(h.begin_session(A, 10).unwrap(), None);
        h.note(A, STEAM_NAME, "Solaire", 10).unwrap();
        let p = h.begin_session(A, 20).unwrap().unwrap();
        assert_eq!(p.times_met, 1);
        assert_eq!(p.last_seen_ns, 10);
        assert_eq!(p.steam_names, vec!["Solaire"]);
        assert_eq!(h.prior(A).unwrap().unwrap().times_met, 2);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn values_are_counted_newest_first() {
        let (dir, h) = tmp("values");
        h.note(A, STEAM_NAME, "old", 1).unwrap();
        h.note(A, STEAM_NAME, "new", 2).unwrap();
        h.note(A, STEAM_NAME, "old", 0).unwrap();
        assert_eq!(h.values(A, STEAM_NAME).unwrap(), vec!["new", "old"]);
        let all = h.all_seen(A).unwrap();
        assert_eq!(all.iter().find(|r| r.1 == "old").unwrap().4, 2);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_by_id_exact_name_or_substring() {
        let (dir, h) = tmp("find");
        h.note(A, STEAM_NAME, "Solaire", 1).unwrap();
        h.note(B, STEAM_NAME, "Solaire of Astora", 1).unwrap();
        assert_eq!(h.find("76561198000000002").unwrap(), vec![B]);
        assert_eq!(h.find("solaire").unwrap(), vec![A], "exact match wins");
        assert_eq!(h.find("Astora").unwrap(), vec![B]);
        assert!(h.find("nobody").unwrap().is_empty());
        h.note(B, STEAM_NAME, "solaire", 2).unwrap();
        let err = h.find_one("Solaire").unwrap_err().to_string();
        assert!(err.contains("several"), "{err}");
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_list_add_remove_and_reload() {
        let (dir, mut h) = tmp("block");
        assert!(h.add_block(A, "cheater", 5).unwrap());
        assert!(!h.add_block(A, "cheater", 6).unwrap());
        assert_eq!(h.blocked(A).unwrap().note, "cheater");
        // A second handle (the CLI) changes the list; the first reloads.
        let path = dir.join("players.sqlite");
        let mut cli = History::open(&path).unwrap();
        cli.add_block(B, "", 7).unwrap();
        assert!(h.blocked(B).is_none());
        h.reload_blocks().unwrap();
        assert!(h.blocked(B).is_some());
        assert!(h.remove_block(A).unwrap());
        assert!(!h.remove_block(A).unwrap());
        assert!(h.blocked(A).is_none());
        drop((h, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates_are_utc_days() {
        assert_eq!(date(0), "1970-01-01");
        // 2026-11-27 00:00:00 UTC
        assert_eq!(date(1_795_737_600 * 1_000_000_000), "2026-11-27");
        assert_eq!(date(951_782_400 * 1_000_000_000), "2000-02-29");
    }

    #[test]
    fn prior_line_lists_other_names() {
        let p = Prior {
            times_met: 3,
            last_seen_ns: 0,
            steam_names: vec!["Now".into(), "Before".into()],
        };
        assert_eq!(
            prior_line("Now", &p, Some("Now")),
            "Now: met before 3x, last 1970-01-01; also known as Before"
        );
    }
}
