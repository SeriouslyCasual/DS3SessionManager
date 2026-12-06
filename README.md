# DS3SessionManager

**See who you're connected to in Dark Souls III, and how good that connection really is.**

DS3SessionManager is a free Windows tool that runs alongside Dark Souls III. For every player in your world it shows their ping, jitter, packet loss, region, and whether the connection is direct or going through a Steam relay. So when an invasion feels laggy, you can see why. It can also keep players you have blocked out of your world.

> **Status: early development.** There's no download yet. The monitor works from source, and a first release will follow once it has been tested in real sessions. Watch or star the repo to hear about it.

## Features

**Available now (build from source)**
- Live list of the players connected to you: Steam name and Steam ID.
- **Ping** (round-trip time), updated continuously, with median and worst-case (95th percentile).
- **Jitter**: how much the ping wobbles.
- **Packet loss estimate.**
- **Direct vs. Steam relay** connection, detected even when Steam itself doesn't flag the relay. For relayed players it also shows the relay server's location (not the player's) and the traffic on each relay connection.
- **Region and distance**, estimated from an offline IP-location database: the player's own rough location (country and province/state) and, separately, the location of the Steam relay in use. Other players' IP addresses are never shown and never sent to any website.
- **Fastest possible ping** for that distance, and how far above it the real ping is. This is handy for spotting bad routes.
- **Your own connection**, measured next to the players' (to your router and to the Steam relay Steam uses), so you can tell whether a lag spike is on your side.
- **Block enforcement**: if a player you blocked on Steam still gets a connection to you, ds3sm cuts it with Windows Firewall rules. A **local block list** does the same for players you don't want to block on Steam itself.
- **Player history**: see when you met a player before and under which Steam names.
- **Borderless window** for Dark Souls III at your desktop's refresh rate.
- Session logging to a local file, an **end-of-run summary** per player, and an anonymized export.

**Planned**
- Simple main view, with a separate *Technical* tab for the detailed numbers.
- In-game overlay.
- Ready-to-run downloads.

## Is it safe to use?

- ds3sm **does not attach to the game or read its memory**. It asks your Steam client which players you're connected to, and it reads Windows' own network statistics to time packets.
- To place relayed players and measure ping exactly, it also reads a little connection information from network packets, using Windows Packet Monitor (`pktmon`, built into Windows): the header a Steam relay server adds, and the IDs inside Steam's connection checks. It never reads the game's own data. While the monitor runs, it starts Packet Monitor with a UDP-only filter and short packet copies kept in memory, and stops it when you quit (if you already had Packet Monitor running, it leaves yours alone). Turn this off with `--no-relay-header`.
- It doesn't inject anything into the game and doesn't change game files or memory.
- **Block enforcement** is on by default, but it only acts on accounts you have blocked on Steam or added to ds3sm's local block list. It adds Windows Firewall rules while the monitor runs and removes them when it stops (see [Blocking players](#blocking-players)). Turn it off with `--no-enforce`.
- The **borderless window** option changes only the game window's frame and size, from outside the game, plus one Windows graphics setting for Dark Souls III (see [Borderless window](#borderless-window)). It runs only when you ask for it.

As with any third-party tool: use it at your own risk. This project isn't affiliated with FromSoftware, Bandai Namco or Valve.

## Privacy

Everything stays on your PC. No accounts, no telemetry, no web lookups of other players. Nothing is uploaded anywhere.

### What ds3sm stores on your PC

The `runs` folder is created in the folder you start ds3sm from.

| What | Where | Contents |
|---|---|---|
| **Run file**, one per monitor run | `runs/<start time>.sqlite` (or `--db <file>`) | Your own Steam ID; the Steam IDs and Steam names of the players in your sessions; the connection measurements (ping, jitter, loss, traffic); the network endpoints of each connection; the location lookups for players and relays; and events such as a player joining, leaving or being blocked. Run files are not anonymized: don't share them as they are. Use `ds3sm export` instead (see [End-of-run summary and export](#end-of-run-summary-and-export)). |
| **Player history** and local block list, kept across runs | `runs/players.sqlite` (or `--players-db <file>`) | For each Steam ID: the Steam names seen, the rough places (country and province/state), how often and when you met; and your local block list with your notes. Never addresses, and never included in an export. Turn it off with `--no-history`. See [Player history](#player-history). |
| **Shared-address index**, kept across runs | `runs/exit_index.sqlite` (or `--exit-index <file>`) | A local index used for the `shared` tag: which players each connection endpoint has carried, stored as salted hashes rather than the values themselves. The salt is kept in the same file, so treat it as private and don't share it. Turn it off with `--no-exit-index`. |
| **Borderless window state** | `runs/borderless_state.txt` | The game window's original style and position, written by `borderless on` so that `borderless off` can restore it. Removed by `borderless off`. |
| **Windows graphics setting** for the game | Registry, `HKEY_CURRENT_USER\Software\Microsoft\DirectX\UserGpuPreferences`, a value named after the game's program path | Written by `borderless on` (not with `--no-optimize`): turns on "Optimizations for windowed games" for Dark Souls III only, keeping any other setting already there. `borderless off --optimize-off` removes it again. |
| **Firewall rules** named `ds3sm-block` | Windows Defender Firewall | Added only when a blocked player connects, and only while the monitor runs. Removed when the monitor stops, or at the next start after a crash (see [Blocking players](#blocking-players)). |
| **Settings file** | `ds3sm.toml`, next to `ds3sm.exe` | Only what you write in it (your location). Never logged or exported. |

**To delete everything ds3sm has stored**, close it and delete the `runs` folder (and `ds3sm.toml`, if you made one). Run `borderless off --optimize-off` first if you used `borderless on`.

## Requirements

- Windows 10 or 11 (64-bit)
- Steam, and Dark Souls III on Steam
- **Run as administrator** for ping measurement and block enforcement. Windows only lets administrators read network timing and add firewall rules. Without admin rights, use `--no-etw`: you still see who's connected, but not their ping, and blocked players aren't enforced.
- Optional, for regions: the free **DB-IP "IP to City Lite"** database (MMDB format) from <https://db-ip.com/db/download/ip-to-city-lite>, saved as `geo/dbip-city-lite.mmdb` next to the program.
- Optional, for better relay detection and network names: the free **DB-IP "IP to ASN Lite"** database (MMDB format) from <https://db-ip.com/db/download/ip-to-asn-lite>, saved as `geo/dbip-asn-lite.mmdb`.
- Optional, for recognising VPN and datacenter addresses: the two IPv4 lists from **X4BNet lists_vpn** (MIT licence), <https://github.com/X4BNet/lists_vpn>: `output/vpn/ipv4.txt` saved as `geo/x4b-vpn-ipv4.txt`, and `output/datacenter/ipv4.txt` saved as `geo/x4b-datacenter-ipv4.txt`. Without them, ds3sm still recognises the VPN and datacenter networks it knows by ASN.
- Optional alternative for regions: MaxMind's free **GeoLite2 City** database (needs a free MaxMind account; download the `GeoLite2-City` database in GeoIP2 Binary `.mmdb` format from <https://www.maxmind.com/en/accounts/current/geoip/downloads>), saved as `geo/GeoLite2-City.mmdb`. Use it with `--geo geo/GeoLite2-City.mmdb`. Unlike DB-IP Lite it gives an accuracy radius for each location.

## Building from source

Install Rust from <https://rustup.rs>, then:

```powershell
git clone https://github.com/SeriouslyCasual/DS3SessionManager
cd DS3SessionManager
cargo build --release
```

The program is `target\release\ds3sm.exe`. The build places the required `steam_api64.dll` beside it automatically.

## Usage

1. **Start Dark Souls III first** and load your character.
2. Open **PowerShell as administrator** in the project folder.
3. Check that everything is detected:
   ```powershell
   .\target\release\ds3sm.exe probe
   ```
4. Start the live monitor:
   ```powershell
   .\target\release\ds3sm.exe monitor
   ```
   To stop it, press **Ctrl+C twice within 3 seconds** (a single press only shows a reminder, so a stray press doesn't end the run). Always stop it this way rather than closing the window: that lets it finish writing the session log (a closed window can leave the last minutes in a separate `-wal` file next to it) and remove its firewall rules. It also stops on its own when the game exits. When it stops, it prints a [summary](#end-of-run-summary-and-export) of every player.

   Distances and the fastest-possible ping need your location. Without it, ds3sm estimates it roughly from your own public address at each start. For exact values, put your approximate location in the [settings file](#settings-file-ds3smtoml), or give it for one run, for example `--home-lat 51.5 --home-lon -0.1`. If Steam switches a bad connection to its TCP fallback, the monitor keeps measuring it (turn this off with `--no-tcp`).

### Commands

| Command | What it does |
|---|---|
| `probe` | Checks that everything is detected: administrator rights, the game, Steam, the databases. Options: `--geo <file>`, `--asn <file>` (same defaults as `monitor`). |
| `monitor` | The live monitor (see [Monitor options](#monitor-options)). |
| `block add` / `remove` / `list` | Your [local block list](#local-block-list). |
| `player <who>` | What the [player history](#player-history) knows about a player. |
| `borderless on` / `off` / `status` | [Borderless window](#borderless-window) for the game. |
| `config` | Shows where the [settings file](#settings-file-ds3smtoml) is and what it sets. |
| `summary <run file>` | The per-player summary of a saved run, e.g. `ds3sm summary runs\1764900000.sqlite`. |
| `export` | An anonymized copy of a run (see [End-of-run summary and export](#end-of-run-summary-and-export)). |

Add `--help` after any command to see all its options.

### Reading the table

| Column | Meaning |
|---|---|
| `st` | `A` = connected, `C` = connecting. A `B` after the letter (`AB`, `CB`) = you have blocked this player, on Steam or in ds3sm's local block list (see [Blocking players](#blocking-players)). `A!` = Steam says connected, but no game data has reached your PC over UDP for several seconds: the connection has moved somewhere the tool can't follow, so the ping, jitter and loss numbers are out of date. This happens when the connection is very bad. (Steam's TCP fallback is followed automatically and shows as `tcp` under `relay` instead, unless you started with `--no-tcp`.) |
| `relay` | `no` = direct. `yes*` = going through a Valve relay server, and ds3sm found the relay's connections. `yes` = Steam says it's relayed, but the relay wasn't found. `tcp` = Steam has moved the connection to its **TCP fallback**, a direct TCP link to the player that it uses when normal (UDP) traffic keeps failing. Other players' movement usually looks choppier on this path than on a normal connection with the same ping. The ping columns then show the lowest of Windows' own measurements of that TCP connection over the last 10 seconds, in whole milliseconds (taking the lowest filters out the extra wait when the other PC delays its acknowledgements). Jitter includes TCP's own resend delay, and `nrep%` shows the share of your packets TCP had to send again (marked `r`). |
| `via` | Which signs of a relay were seen: `F` Steam's own flag, `P` the traffic pattern, `A` the network owner (needs the ASN database), `L` ds3sm's built-in list of Valve relay addresses. `-` = none. |
| `last` / `med` / `p95` | Latest, typical and worst-case ping in milliseconds. Through a relay, this is the full round trip to the player and back, not just to the relay. With relay header reading on (the default), each of Steam's checks is matched to its own answer, so even very high pings (over half a second) are measured correctly; without it, pings above about 490 ms can read too low. |
| `sd` / `ipdv` | Two measures of how much the ping varies (ms). Lower is smoother. |
| `jit` | Jitter of the game data arriving from that player (ms, RFC 3550). The other player's game sends a packet about 12 times a second; this shows how unevenly they arrive. Well below 1 ms on a home network, a few ms through a relay. It's updated with every packet, so it reacts much faster than the ping columns. |
| `nrep%` | Share of Steam's connection checks that got no reply: a loss estimate |
| `pps_in` / `pps_out` | Packets per second to and from that player (all relay connections included) |
| `player` | The player's own rough location: country and province/state (e.g. `CA-BC`). For a relayed player this can take a little while (see below). `-` until it is known. Tags: `vpn` = a listed VPN network; `dc/vpn` = a datacenter (a VPN on rented servers, a cloud server or a gaming accelerator); `sat` = a satellite ISP. For these the place shown is the network's, not the player's. Two more tags come from ds3sm's own measurements and mean *likely*, not certain: `shared` = this exact address has carried two or more different players (a VPN exit, or a mobile carrier's or household's shared address); `infl+` = on a direct path, the lowest ping is more than 3 times and 40 ms above the fastest possible for that distance (a VPN exit far from the player, or a long detour). `geo?` = you have both location databases (DB-IP and GeoLite2) and they disagree by country or by more than 500 km; a note below the table shows both answers. No tag: none of these apply, most likely a home connection. |
| `relay_loc` | The Steam relay in use: its site code and city (e.g. `sea Seattle`). `-` for a direct connection. |
| `km` | Estimated distance to the player (needs `--home-lat`/`--home-lon`). |
| `bound` | Fastest physically possible ping for that distance |
| `infl` | Actual ping ÷ fastest possible. Around 1.5–4 is normal (long paths near 2, short paths higher); much higher suggests a long route, a relay or a VPN. Left blank when the player's own location isn't known (including `vpn`, `dc/vpn` and `sat` rows). `loc?` = the ping is too short for that distance, so the location can't be the player's. For those rows a note below the table gives the farthest the player can be, worked out from the ping. |

`-` means "not available for this connection". The tool never guesses.

For a relayed player, a **Relay for …** section below the table lists each relay connection: its role, the relay site, packets per second, data sent and received, and an estimate of the game data with the relay's own headers removed. Its `player location` line says whether the player's rough location could be worked out, and how sure the match is:

- **reported by Steam**: Steam itself reported it.
- **by session ID (exact)**: matched to the right player exactly, by the session ID in Steam's connection checks.
- **the relay header (timing)** or **by stream timing**: matched by timing. ds3sm only links when exactly one player fits, and waits about 25 seconds before deciding. An exact match always replaces a timing match.

The address is used only to look up the player's rough location; it's never shown.

If two players happen to use the same relay connection, their ping checks can't be told apart by size and timing. With relay header reading on, each check is still matched exactly; without it, ds3sm holds back new ping samples for both until that ends (a `shared relay` note says so).

Steam doesn't always say when it relays a connection, so ds3sm treats a player as relayed if any of the signs in `via` appear. To choose which signs count, use for example `--relay-detect F,L`. All four are always recorded in the session log.

### Lines above and below the table

| Line | Meaning |
|---|---|
| `home: ...` | Where your own location comes from: `--home-lat`/`--home-lon`, `ds3sm.toml` (exact), or an estimate from your public address (with its accuracy, e.g. `within ~50 km`). If your own address belongs to a VPN, datacenter or satellite network, it doesn't show where you are, so distances are left out until you set your location. |
| `your connection (last 30 s): ...` | Your own connection (see below): the typical ping to your router and to the Steam relay, and how many checks were lost. |
| `!! N players stalled at once` | Two or more players' pings stopped at the same moment. The line gives the likely cause (see below). |
| `BLOCKED <name>: ...` | A blocked player has a connection to you: why (blocked on Steam, or on your ds3sm block list with your note) and how many firewall rules are enforcing the block. `no path to block yet (or enforcement off)` = no rule is in force for this player. |
| `<name>: met before Nx, last <date>` | A returning player, from the [player history](#player-history), with other Steam names they used before. |
| `ONE-SIDED <name>: ...` | The two directions of this connection take different paths (see below). |

### Your own connection

While the monitor runs, it pings your router and the Steam relay that Steam itself uses, once a second (a few bytes each). The `your connection` line shows the results. When two or more players stall at the same moment, the monitor compares this with your own connection and tells you the likely cause:

- **your local network (Wi-Fi, cable or router) stalled too**: the problem is in your home.
- **your router was fine but Steam's relay stopped answering**: your internet connection or provider.
- **your router and Steam's relay answered normally**: most likely not your connection, but a shared Steam path or the players themselves.
- **several players at once usually means your side (baseline off)**: your own connection isn't being measured, so this is only a hint.

Turn this off with `--no-baseline`. One single check is still sent at start to estimate your location, unless you set it yourself.

### One-sided connections

Sometimes your packets go straight to the other player while theirs come through a Steam relay, or the reverse. When this lasts for at least 20 seconds, a `ONE-SIDED` line says which way round it is. Your ping then measures a different round trip from the other player's ping, so the two of you can see quite different numbers. The player whose packets take the faster path is seen sooner on the other screen. The end-of-run summary lists these connections too.

### Monitor options

| Option | What it does |
|---|---|
| `--home-lat <deg>` / `--home-lon <deg>` | Your location for this run (overrides `ds3sm.toml`). |
| `--no-etw` | Run without administrator rights: no ping, jitter or loss. |
| `--no-tcp` | Don't follow Steam's TCP fallback. |
| `--no-relay-header` | Don't read Steam relay headers (no Packet Monitor). |
| `--no-enforce` | Don't enforce blocks (no firewall rules). |
| `--no-baseline` | Don't measure your own connection. |
| `--borderless` | Make the game window borderless and keep it that way (see [Borderless window](#borderless-window)). |
| `--relay-detect <letters>` | Which relay signs count, e.g. `F,L` (default `F,P,A,L`). |
| `--players-db <file>` | Where the player history and local block list are kept (default `runs/players.sqlite`). |
| `--no-history` | Don't keep a player history. The local block list is then not enforced either; Steam blocks still are. |
| `--exit-index <file>` / `--no-exit-index` | Where the shared-address index is kept (default `runs/exit_index.sqlite`), or turn it off. |
| `--db <file>` | Session log file for this run (default `runs/<start time>.sqlite`). |
| `--label <text>` | A note saved with the run, e.g. what you were testing. |
| `--quiet` | Don't draw the table; only log. |
| `--geo <file>` | Location database (default `geo/dbip-city-lite.mmdb`). |
| `--asn <file>` | Network-owner database (default `geo/dbip-asn-lite.mmdb`). |
| `--vpn-list <file>` / `--dc-list <file>` | VPN and datacenter lists (defaults `geo/x4b-vpn-ipv4.txt`, `geo/x4b-datacenter-ipv4.txt`). |
| `--interval-ms <ms>` | How often Steam is asked and the table redrawn (default 500). |
| `--window <n>` | How many ping samples the `med`, `p95`, `sd` and `ipdv` columns use (default 20). |
| `--req-size <bytes>` / `--reply-size <bytes>` | Size of Steam's connection checks, used to recognise them (defaults 56 and 68). Leave these alone unless a Steam update changes the sizes. |

## Blocking players

Dark Souls III normally drops a player you have blocked on Steam by itself. Some players get past that and stay connected. ds3sm watches for this and cuts the connection at the network level instead.

**What it does.** While the monitor runs, it checks every account you have blocked on Steam, plus every player on your [local block list](#local-block-list). As soon as Steam has a connection with one of them, ds3sm blocks the connection paths of that player's session with Windows Firewall rules, all at once, and adds a rule for each new path that appears. It never blocks a whole Steam relay server (only the one relay connection that player's session uses), never anything another connected player is using, and skips addresses on local networks. It doesn't touch the game or Steam itself, and it never acts on players you haven't blocked.

**It is on by default.** It needs an administrator terminal; without one, the monitor prints a note and runs without it. Turn it off with `--no-enforce`.

**In the table.** A blocked player shows a `B` in the `st` column, and a `BLOCKED` line below the table gives the number of firewall rules enforcing the block.

**The firewall rules.** Every rule ds3sm adds is named **`ds3sm-block`**, so you can find them in *Windows Defender Firewall with Advanced Security*. Rules for a relay connection go when that session ends. The other rules stay until the monitor stops, or until you unblock the player. All of them are removed when the monitor stops, also when it stops because of an error. Closing the console window also removes them. If it couldn't clean up (for example the PC crashed), the leftover rules are removed the next time the monitor starts as administrator. To remove them by hand, run this in an administrator terminal:

```powershell
netsh advfirewall firewall delete rule name=ds3sm-block
```

Enforcement can only block paths the monitor can see, so it can't promise to stop every way of getting past a block.

### Local block list

The local block list lets you block a player the same way, without blocking them on Steam. A running monitor picks up changes within a few seconds.

```powershell
.\target\release\ds3sm.exe block add <SteamID> --note "why"
.\target\release\ds3sm.exe block remove <SteamID>
.\target\release\ds3sm.exe block list
```

Instead of a Steam ID (the 17-digit SteamID64), you can give a Steam name the player history has seen. If several players match, ds3sm lists them so you can pick the Steam ID. The note is shown in the monitor's `BLOCKED` line. The list is kept in the player history file; use `--players-db <file>` if you keep it elsewhere. It is only enforced while the player history is on (not with `--no-history`).

## Player history

The monitor remembers the players you meet, in `runs/players.sqlite`: for each Steam ID, when you first and last met, how many times, the Steam names they used, and their rough places (country and province/state). It never stores addresses. A returning player gets a `met before` line below the table.

To look a player up:

```powershell
.\target\release\ds3sm.exe player <SteamID>
```

You can also give a Steam name seen before. It shows how often and when you met, whether the player is on your local block list, and each name and place with the dates it was seen. Use `--players-db <file>` for a different file, run the monitor with `--no-history` to stop keeping it, or delete the file to reset it.

## Borderless window

Exclusive fullscreen runs your monitor at the game's 60 Hz. A borderless window keeps your desktop's refresh rate, so each frame reaches the screen sooner. ds3sm does this from outside the game, without touching its memory.

1. In the game's settings, choose **windowed** mode at your monitor's resolution.
2. Run `.\target\release\ds3sm.exe borderless on`. This removes the window frame, makes the window cover the monitor the game is on, and turns on Windows' **"Optimizations for windowed games"** for Dark Souls III only (the same per-game setting as in Windows' graphics settings; it takes effect the next time the game starts). Add `--no-optimize` to leave that setting alone.

| Command | What it does |
|---|---|
| `borderless on` | Make the game borderless (see above). |
| `borderless off` | Put the window frame back. Add `--optimize-off` to also remove the Dark Souls III optimization setting. |
| `borderless status` | Show the window, the monitor and the Windows settings that affect latency (windowed-game optimizations, hardware-accelerated GPU scheduling, Game Mode). |
| `monitor --borderless` | Make the game borderless and keep it so while the monitor runs (reapplied if the game puts its frame back). |

If the game's resolution doesn't match the monitor, ds3sm prints a warning: the frames are then scaled, which can add delay.

## Settings file (ds3sm.toml)

ds3sm reads an optional settings file, `ds3sm.toml`, in the same folder as `ds3sm.exe` (when built from source, `target\release\`). Run `ds3sm config` to see where it is and what it sets. It is a plain text file; `#` starts a comment.

| Key | Meaning | Default |
|---|---|---|
| `home_lat` | Your latitude, from -90 (south) to 90 (north) | not set: estimated from your public address at each start |
| `home_lon` | Your longitude, from -180 (west) to 180 (east) | not set (both keys are needed) |

```toml
# ds3sm.toml
home_lat = 51.5
home_lon = -0.1
```

`--home-lat`/`--home-lon` on the command line override the file for one run.

## End-of-run summary and export

When the monitor stops, it prints one line per player. Run `ds3sm summary <run file>` to see it again for any saved run.

| Column | Meaning |
|---|---|
| `player` | Steam name |
| `session` | Time connected |
| `ping med/p95/max` | Typical, worst-case and highest ping (ms) |
| `spikes` | Ping samples 30 ms or more above that player's typical ping |
| `stall` | Longest gap between ping samples while connected, when over 2 s |
| `jit` | Typical jitter (ms) |
| `relay` | The Steam relay site, `direct`, or `?` |
| `place` | The player's country |
| `ended` | `left`, `still on at stop`, or `blocked` |

One-sided connections are listed below it.

To share a run without personal data, export it as anonymized CSV files:

```powershell
.\target\release\ds3sm.exe export --db runs\<run>.sqlite --out exports\run-01 --salt <secret>
```

This writes four files (`rtt.csv`, `state.csv`, `peers.csv`, `traffic.csv`). In them, Steam IDs are replaced by codes made from your secret `--salt`, Steam names are left out, connection endpoints are cut down to their network (the last of the four numbers is dropped), and each player's location is reduced to the country and the distance rounded to 50 km. Use the same salt to link several runs, and never publish it. `--label <text>` adds a label to every row (default `run`).

## Troubleshooting

| Problem | Fix |
|---|---|
| `Steam: SteamAPI_InitFlat failed` | Make sure Steam is running and you're logged in. |
| `ETW kernel UDP trace: needs administrator` | Run the terminal as administrator. |
| Steam says the game is already running | Close `ds3sm` before starting the game. Always start the game first. |
| No players listed | You need to be in a multiplayer session (summoned, summoning or invaded). |
| Ping column empty | Run `probe` and include its output when you report the issue. |
| `relay header reading: paused (heavy traffic)` | Your PC is receiving a lot of data (a download, say). Reading relay headers pauses to keep the cost low and tries again 30 seconds later. |
| `relay header reading: off` with a note at startup | Windows Packet Monitor couldn't start (it needs Windows 10 version 2004 or later and an administrator terminal). Everything else works; fewer relayed players can then be placed, and very high pings can read too low. Run `ds3sm relay-header-test` to check it. |
| Packet Monitor still running after ds3sm was closed forcibly | Run `pktmon stop` and `pktmon filter remove` in an administrator terminal. |
| `note: not elevated, so blocked players can't be enforced` | Run the terminal as administrator. Firewall rules need it. |
| `ds3sm-block` firewall rules still there after ds3sm was closed forcibly | Start the monitor again as administrator (it removes them at start), or run `netsh advfirewall firewall delete rule name=ds3sm-block` in an administrator terminal. |
| A friend can't connect | Check `ds3sm block list` and your Steam block list. Enforcement only acts on blocked accounts; `--no-enforce` turns it off. |
| `home: unknown: your own address is on a ... network` | You're on a VPN (or similar), so your location can't be estimated. Set `home_lat` and `home_lon` in `ds3sm.toml`. |
| `no player matches` or `matches several players` | Give the 17-digit Steam ID instead of a name. Names only work for players the history has seen. |
| `borderless`: `Dark Souls III isn't running` or `the game window isn't open yet` | Start the game and wait for its window first. |
| `borderless`: `the game renders at ... so its frames are scaled` | Set the game to windowed mode at your monitor's resolution. |

## Credits

- Inspired by **DS3ConnectionInfo** and **SteamP2PInfo** by tremwil. Their ideas showed this was possible. No code from them is used.
- IP geolocation and network data by [DB-IP](https://db-ip.com) (CC BY 4.0).
- VPN and datacenter address lists by [X4BNet lists_vpn](https://github.com/X4BNet/lists_vpn) (MIT), built partly from IPLocate data (CC BY-SA 4.0).
- Optional GeoLite2 support: this product includes GeoLite2 data created by MaxMind, available from [maxmind.com](https://www.maxmind.com), when you download and use that database.
- Valve's address space from [RIPEstat](https://stat.ripe.net), and Steam relay site locations from Steam's public relay network configuration.
- Developed in part as a networking research project. Research notes and progress logs are on the [project site](https://seriouslycasual.github.io/DS3SessionManager/).

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## License

MIT. See [LICENSE](LICENSE).
