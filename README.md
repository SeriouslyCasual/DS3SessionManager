# DS3SessionManager

ds3sm (DS3SessionManager) is a free Windows program that runs beside Dark Souls III and shows who you are connected to. For each player it shows their ping, jitter and lost replies, whether the connection is direct or through a Steam relay, and their country and province/state. It can keep players you have blocked out of your world, and it remembers the players you met.

This is a beta. Please report what looks wrong (see [Reporting a problem](#reporting-a-problem)).

![The Session page: four players with their place, ping and path, two of them through a Steam relay](guides/images/session.png)

![The Blocks page: a temporary block, a ds3sm block, Steam blocks and a linked account](guides/images/blocks.png)

![The overlay: the players, their levels and pings, and three alerts](guides/images/overlay.png)

The players in these pictures are invented.

## Download

Get the zip from the [`v0.1.0-beta.2` release](https://github.com/SeriouslyCasual/DS3SessionManager/releases/tag/v0.1.0-beta.2) (a pre-release). It is one zip with a `ds3sm` folder; there is no installer. The program is not signed: compare the zip's SHA-256 checksum with the value on the release page before you use it.

The [user guide](guides/user-guide.md) has the steps: checking the download, unpacking, the first start, every page and setting, updating and removing ds3sm.

## Requirements

- Windows 10 version 2004 or later, or Windows 11, 64-bit.
- Steam running and signed in, and Dark Souls III on Steam.
- Administrator rights. Windows asks for them each time ds3sm starts.

## What it shows and does

- The players connected to you: Steam name and, with "Read the game" on, character name, side, soul level, equipment and stats.
- For each player: ping, jitter, the share of checks with no reply, the last minute of ping, and whether the connection is direct, through a Steam relay or on Steam's TCP fallback.
- Each player's country and province/state, from the data files in the `geo` folder.
- Your own connection beside the players', and the likely cause when several players stall at once.
- Blocks: keeps players you blocked on Steam or on ds3sm's own list out with Windows Firewall rules; temporary Steam blocks it reminds you to remove; players who have probably blocked you.
- Player history: names used, when you met, your notes and tags, and accounts that play copies lent by the same Family Sharing lender.
- Two optional game actions: leaving the current session, and making the game read its block list again.
- An optional overlay, alert sounds and hotkeys; an optional borderless game window and highest refresh rate in fullscreen.

## Game access and risk

While Dark Souls III runs, ds3sm reads the game's memory to show characters, levels and alerts. Two optional actions change the running game: leaving a session and refreshing the block list. One switch, "Read the game", turns all of this off; ds3sm then only watches the network. It never changes the game's files. The block-list refresh also runs by itself when your Steam block list changes (on at first). Each action can be switched off on its own under Settings, Actions.

With those functions on, ds3sm writes to the game. That carries inherent risk, the same as any third-party tool that modifies the game. Use ds3sm at your own risk.

## Privacy

ds3sm has no account, no telemetry and no updater, and it uploads nothing. Everything it keeps stays in its own folder on your PC. Its own network traffic is limited to small connection checks; the [user guide](guides/user-guide.md#your-data-and-privacy) has the detail.

## Reporting a problem

Open an issue on this repository's [Issues](https://github.com/SeriouslyCasual/DS3SessionManager/issues) page and describe the problem in words: what happened, what you expected, the steps, the build line from Settings, About, your Windows version, and whether "Read the game" was on.

Never attach the problem report zip or run files, and never post screenshots that show other players' names or Steam IDs. They hold other players' data.

## Building from source

The release is built with Rust 1.98.1 (target `x86_64-pc-windows-msvc`) on Windows. Install Rust from <https://rustup.rs>, then:

```powershell
git clone https://github.com/SeriouslyCasual/DS3SessionManager
cd DS3SessionManager
cargo build --release
```

This builds both programs in `target\release\`: `ds3sm.exe`, the window, and `ds3sm-cli.exe`, the command-line program. The build puts `steam_api64.dll` beside them. Keep that folder somewhere only you can write to, because the programs run as administrator and load the DLL from their own folder.

The `geo` data files are not part of the source. To make the same zip as the release, download the four files into one folder (their sources and licences are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)) and run, with Python 3.11 or newer:

```powershell
python -I tools/build_release.py --geo <folder>
```

The script's opening comment describes each step.

`cargo build --release --no-default-features` builds the command-line program alone, without the game reader or the game actions. It never opens the game.

## Command line

`ds3sm-cli.exe` is not in the zip; it is for those who build from source. Start Dark Souls III first and run it in an administrator terminal. Stop the monitor with Ctrl+C twice within 3 seconds.

| Command | What it does |
|---|---|
| `probe` | Checks administrator rights, the game, Steam and the data files. |
| `monitor` | The live table of players, logged to a run file in `runs\`. |
| `check` | Tests your own connection for a few seconds. Needs neither the game nor Steam. |
| `leave` | Leaves the current session by the firewall (at most 45 s). |
| `block` | ds3sm's own block list and temporary Steam blocks. |
| `player <who>` | What the player history knows about a player; notes, tags and linked accounts. |
| `borderless on` / `off` / `status` | The borderless game window. |
| `config` | Where the settings file `ds3sm.toml` is and what it sets. |
| `summary <run file>` | The per-player summary of a saved run. |
| `export` | An anonymized copy of a run as CSV files. |
| `game`, `act` | Reading the game, and the two game actions (not with `--no-default-features`). |

Run `ds3sm-cli --help`, or `--help` after any command, for every option.

## Licence and credits

ds3sm is under the MIT licence. See [LICENSE](LICENSE).

- Inspired by DS3ConnectionInfo and SteamP2PInfo by tremwil. No code from them is used.
- IP Geolocation by [DB-IP](https://db-ip.com) (CC BY 4.0).
- VPN and datacenter lists by [X4BNet lists_vpn](https://github.com/X4BNet/lists_vpn) (MIT), built partly from IPLocate data (CC BY-SA 4.0).
- Fonts, the Steam library and the Rust packages, with their licences and notices: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Notes on how the measurements were tested are on the [project site](https://seriouslycasual.github.io/DS3SessionManager/).

This project is not affiliated with FromSoftware, Bandai Namco or Valve.
