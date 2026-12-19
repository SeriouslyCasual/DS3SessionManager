//! `ds3sm-cli game`: print what the game reader sees (`game` feature).
//!
//! Shows which bases the AOB scans found, this player's session role, join
//! method and invasion search, the size of the game's block list, the current
//! session players, the game's Recently Played With list and the
//! player counts. With Steam available it also cross-checks identities:
//! each session player's game-side SteamID64 against Steam's own P2P
//! sessions (see [`identity_check`]). `--watch` refreshes every interval.
//!
//! Nothing else depends on this module: the identity check it shares with
//! the monitor lives in `game.rs`.

use crate::game::{
    Game, Identity, PlayerData, armor_text, character_type_name, covenant_name, good_text,
    identity_check, invade_type_name, nat_text, ring_text, team_name, weapon_text,
};
use crate::model::SteamId;
use crate::steam::Steam;
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;

/// Options for `ds3sm-cli game`.
#[derive(clap::Args, Clone, Debug)]
pub struct GameArgs {
    /// Keep refreshing instead of printing once.
    #[arg(long)]
    pub watch: bool,
    /// Refresh interval for `--watch`, ms (at least 100).
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..))]
    pub interval_ms: u64,
    /// Also print attributes and equipment.
    #[arg(long)]
    pub full: bool,
}

fn data_line(d: &PlayerData) -> String {
    format!(
        "{:<16} sid={:<17} SL{:<3} wpn+{:<2} HP {}/{} cov={} invade={} nat={}",
        d.name,
        d.steam_id
            .map_or_else(|| format!("?{}", d.steam_id_text), |s| s.to_string()),
        d.soul_level,
        d.reinforce_lv,
        d.hp,
        d.max_hp,
        covenant_name(d.covenant),
        invade_type_name(d.invade_type),
        nat_text(d.nat_type),
    )
}

fn list(ids: &[u32], f: fn(u32) -> String) -> String {
    format!(
        "[{}]",
        ids.iter().map(|&v| f(v)).collect::<Vec<_>>().join(", ")
    )
}

fn details(d: &PlayerData) -> String {
    let a = &d.attributes;
    let e = &d.equipment;
    format!(
        "      VIG {} ATT {} END {} VIT {} STR {} DEX {} INT {} FTH {} LCK {}\n      R {} L {} head {} chest {} arms {} legs {} rings {} cov-item {}",
        a.vigor,
        a.attunement,
        a.endurance,
        a.vitality,
        a.strength,
        a.dexterity,
        a.intelligence,
        a.faith,
        a.luck,
        list(&e.right_hand, weapon_text),
        list(&e.left_hand, weapon_text),
        armor_text(e.head),
        armor_text(e.chest),
        armor_text(e.arms),
        armor_text(e.legs),
        list(&e.rings, ring_text),
        good_text(e.covenant_item),
    )
}

fn print_once(game: &Game, steam: Option<&Steam>, full: bool) {
    let players = game.session_players();
    match game.session_role() {
        Some(r) => println!("session role: {}", r.label()),
        None => println!("session role: unavailable"),
    }
    match game.join_method_raw() {
        Some(v) => println!(
            "joining by: {} (raw {v}; the game shows it only while joining)",
            crate::game::JoinMethod::from_raw(v).label()
        ),
        None => println!("joining by: unavailable"),
    }
    match game.searching_invasion() {
        Some(s) => println!(
            "searching for an invasion: {}",
            if s { "yes" } else { "no" }
        ),
        None => println!("searching for an invasion: unavailable"),
    }
    // The count only: the account IDs are never printed.
    match game.block_list() {
        Some(b) => println!(
            "block list in game: {} account(s), next refresh in {:.0} s (found via {})",
            b.ids.len(),
            b.refresh_in_s(),
            b.via
        ),
        None => println!("block list in game: not found"),
    }
    match game.counts() {
        Some((p, ph)) => println!("world: {p} players, {ph} phantoms"),
        None => println!("world: counts unavailable"),
    }
    let steam_peers: Option<HashSet<SteamId>> = steam.map(|s| {
        // Ask about the slots' own IDs too: a player missing from the
        // coplay list (a blocked one) is otherwise read as "no session".
        let extra: Vec<SteamId> = players.iter().filter_map(|p| p.data.steam_id).collect();
        s.active_peers_with(&extra)
            .0
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    });
    let (ids, unclaimed) = match &steam_peers {
        Some(peers) => {
            let (ids, un) = identity_check(&players, peers);
            (Some(ids), un)
        }
        None => (None, Vec::new()),
    };
    println!("session players: {}", players.len());
    for (i, p) in players.iter().enumerate() {
        let check = match ids.as_ref().map(|v| &v[i]) {
            Some(Identity::Confirmed) => "steam:ok",
            Some(Identity::NoSteamSession) => "steam:NO-SESSION",
            Some(Identity::Unreadable) => "steam:?",
            None => "",
        };
        println!(
            "  slot {} {} (team {}) {} {check}",
            p.slot,
            character_type_name(p.character_type),
            team_name(p.team_type),
            data_line(&p.data)
        );
        if full {
            println!("{}", details(&p.data));
        }
    }
    if !unclaimed.is_empty() {
        println!(
            "steam sessions no game player claims: {}",
            unclaimed
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let recent = game.recent_players();
    println!("recently played with: {}", recent.len());
    for d in &recent {
        println!("  {}", data_line(d));
        if full {
            println!("{}", details(d));
        }
    }
}

pub fn run(a: GameArgs) -> Result<()> {
    let game = Game::attach()?;
    println!("Dark Souls III pid {} (read-only)", game.pid);
    for b in &game.bases {
        match &b.addr {
            Ok(addr) => println!("  {:<21} found at {addr:#x}", b.name),
            Err(e) => println!("  {:<21} NOT FOUND: {e}", b.name),
        }
    }
    println!(
        "item names known: {} (src/ds3_items.tsv)",
        crate::itemnames::table().len()
    );
    // Steam is optional here: without it the identity check is skipped.
    let steam = match Steam::init() {
        Ok(s) => Some(s),
        Err(e) => {
            println!("Steam unavailable, identity check skipped: {e:#}");
            None
        }
    };
    if a.watch {
        // Without this, cmd.exe and older consoles print the clear-screen
        // codes as text instead of redrawing (the monitor does the same).
        crate::win::enable_ansi();
    }
    loop {
        if let Some(s) = &steam {
            s.run_callbacks();
        }
        if !game.alive() {
            println!("game exited");
            return Ok(());
        }
        if a.watch {
            print!("\x1b[2J\x1b[H");
        }
        print_once(&game, steam.as_ref(), a.full);
        if !a.watch {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(a.interval_ms));
    }
}
