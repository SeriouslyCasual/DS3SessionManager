# DS3SessionManager

**See who you're connected to in Dark Souls III, and how good that connection really is.**

DS3SessionManager is a free Windows tool that runs alongside Dark Souls III. For every player in your world it shows their ping, jitter, packet loss, region, and whether the connection is direct or going through a Steam relay. So when an invasion feels laggy, you can see why.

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
- Session logging to a local file, plus an anonymized export.

**Planned**
- Simple main view, with a separate *Technical* tab for the detailed numbers.
- **"Am I lagging?"** check: test your own connection and see whether the problem is on your side or theirs.
- Borderless-window option and an in-game overlay.
- Peer blocking.
- Ready-to-run downloads.

## Is it safe to use?

- The monitor is **read-only**. It never modifies the game. It asks your Steam client which players you're connected to, and it reads Windows' own network statistics to time packets.
- To place relayed players and measure ping exactly, it also reads a little connection information from network packets, using Windows Packet Monitor (`pktmon`, built into Windows): the header a Steam relay server adds (which says which player the packet is from), and the IDs inside Steam's connection checks. It never reads the game's own data. While the monitor runs, it starts Packet Monitor with a UDP-only filter and short packet copies kept in memory, and stops it when you quit (if you already had Packet Monitor running, it leaves yours alone). Turn this off with `--no-relay-header`.
- It doesn't inject anything into the game and doesn't change game files or memory.
- Any future feature that does more will be **off by default**, clearly labelled, and only released after thorough testing.

As with any third-party tool: use it at your own risk. This project isn't affiliated with FromSoftware, Bandai Namco or Valve.

## Privacy

- Everything stays on your PC. No accounts, no telemetry, no web lookups of other players.
- Session logs are saved locally in the `runs` folder. The `export` command produces versions with Steam IDs replaced by random-looking codes and IP addresses shortened.
- To notice shared exits across sessions, ds3sm keeps `runs/exit_index.sqlite`: for each address, which players it carried, stored only as salted hashes (no addresses or Steam IDs). Delete the file to reset it, or run with `--no-exit-index` to turn it off.

## Requirements

- Windows 10 or 11 (64-bit)
- Steam, and Dark Souls III on Steam
- **Run as administrator** for ping measurement. Windows only lets administrators read network timing. Without admin rights, use `--no-etw`: you still see who's connected, but not their ping.
- Optional, for regions: the free **DB-IP "IP to City Lite"** database (MMDB format) from <https://db-ip.com/db/download/ip-to-city-lite>, saved as `geo/dbip-city-lite.mmdb` next to the program.
- Optional, for better relay detection and network names: the free **DB-IP "IP to ASN Lite"** database (MMDB format) from <https://db-ip.com/db/download/ip-to-asn-lite>, saved as `geo/dbip-asn-lite.mmdb`.
- Optional, for recognising VPN and datacenter addresses: the two IPv4 lists from **X4BNet lists_vpn** (MIT licence), <https://github.com/X4BNet/lists_vpn>: `output/vpn/ipv4.txt` saved as `geo/x4b-vpn-ipv4.txt`, and `output/datacenter/ipv4.txt` saved as `geo/x4b-datacenter-ipv4.txt`. Without them, ds3sm still recognises the VPN and datacenter networks it knows by ASN.
- Optional alternative for regions: MaxMind's free **GeoLite2 City** database (needs a free MaxMind account; download the `GeoLite2-City` database in GeoIP2 Binary `.mmdb` format from <https://www.maxmind.com/en/accounts/current/geoip/downloads>), saved as `geo/GeoLite2-City.mmdb`. Use it with `--geo geo/GeoLite2-City.mmdb`. Unlike DB-IP Lite it gives an accuracy radius for each location. `ds3sm geo-compare --db runs\<run>.sqlite` shows how far the two databases' answers are apart for the players in a session.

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
4. Start the live monitor (Ctrl+C to stop):
   ```powershell
   .\target\release\ds3sm.exe monitor
   ```
   Always stop it with **Ctrl+C** rather than closing the window: that lets it finish writing the session log (a closed window can leave the last minutes in a separate `-wal` file next to it). It also stops on its own when the game exits.

   Add your approximate location to see distances and the fastest-possible ping, for example `--home-lat 51.5 --home-lon -0.1`. If Steam switches a bad connection to its TCP fallback, the monitor keeps measuring it (turn this off with `--no-tcp`).

### Reading the table

| Column | Meaning |
|---|---|
| `st` | `A` = connected, `C` = connecting. `A!` = Steam says connected, but no game data has reached your PC over UDP for several seconds: the connection has moved somewhere the tool can't follow, so the ping, jitter and loss numbers are out of date. This happens when the connection is very bad. (Steam's TCP fallback is followed automatically and shows as `tcp` under `relay` instead, unless you started with `--no-tcp`.) |
| `relay` | `no` = direct. `yes*` = going through a Valve relay server, and ds3sm found the relay's connections. `yes` = Steam says it's relayed, but the relay wasn't found. `tcp` = Steam has moved the connection to its **TCP fallback**, a direct TCP link to the player that it uses when normal (UDP) traffic keeps failing. Other players' movement usually looks choppier on this path than on a normal connection with the same ping. The ping columns then show the lowest of Windows' own measurements of that TCP connection over the last 10 seconds, in whole milliseconds (taking the lowest filters out the extra wait when the other PC delays its acknowledgements). Jitter includes TCP's own resend delay, and `nrep%` shows the share of your packets TCP had to send again (marked `r`). |
| `via` | Which signs of a relay were seen: `F` Steam's own flag, `P` the traffic pattern, `A` the network owner (needs the ASN database), `L` ds3sm's built-in list of Valve relay addresses. `-` = none. |
| `last` / `med` / `p95` | Latest, typical and worst-case ping in milliseconds. Through a relay, this is the full round trip to the player and back, not just to the relay. With relay header reading on (the default), each of Steam's checks is matched to its own answer, so even very high pings (over half a second) are measured correctly; without it, pings above about 490 ms can read too low. |
| `sd` / `ipdv` | Two measures of how much the ping varies (ms). Lower is smoother. |
| `jit` | Jitter of the game data arriving from that player (ms, RFC 3550). The other player's game sends a packet about 12 times a second; this shows how unevenly they arrive. Well below 1 ms on a home network, a few ms through a relay. It's updated with every packet, so it reacts much faster than the ping columns. |
| `nrep%` | Share of Steam's connection checks that got no reply: a loss estimate |
| `pps_in` / `pps_out` | Packets per second to and from that player (all relay connections included) |
| `player` | The player's own rough location: country and province/state (e.g. `CA-BC`). For a relayed player, Steam only gives the relay's address, so ds3sm finds the player's own address from their traffic (see below). `-` until it has. Tags: `vpn` = a listed VPN network; `dc/vpn` = a datacenter (a VPN on rented servers, a cloud server or a gaming accelerator); `sat` = a satellite ISP. For these the place shown is the network's, not the player's. Two more tags come from ds3sm's own measurements and mean *likely*, not certain: `shared` = this exact address has carried two or more different players (a VPN exit, or a mobile carrier's or household's shared address); `infl+` = on a direct path, the lowest ping is more than 3 times and 40 ms above the fastest possible for that distance (a VPN exit far from the player, or a long detour). No tag: none of these apply, most likely a home connection. |
| `relay_loc` | The Steam relay in use: its site code and city (e.g. `sea Seattle`). `-` for a direct connection. |
| `km` | Estimated distance to the player (needs `--home-lat`/`--home-lon`). |
| `bound` | Fastest physically possible ping for that distance |
| `infl` | Actual ping ÷ fastest possible. Around 2–4 is normal; much higher suggests a long route, a relay or a VPN. Left blank when the player's own location isn't known (including `vpn`, `dc/vpn` and `sat` rows). `loc?` = the ping is too short for that distance, so the location can't be the player's. For those rows a note below the table gives the farthest the player can be, worked out from the ping. |

`-` means "not available for this connection". The tool never guesses.

For a relayed player, a **Relay for …** section below the table lists each relay connection: its role, the relay site, packets per second, data sent and received, and an estimate of the game data with the relay's own headers removed. Its `player address` line says whether the player's own address has been found, and how:

- **reported by Steam**: the player was on a direct connection at some point, so Steam gave their address.
- **the player's own checks for this session (exact)**: often only *your* traffic goes through the relay, while the other player's game sends straight to your PC, together with Steam's connection checks. Those checks carry the same session ID as the checks on the relay connection Steam reports for that player, so the address is matched to the right player exactly.
- **the relay header** or **direct inbound stream (timing)**: for players whose packets only arrive through a relay, the relay's header names the player, but nothing ties it to a session. ds3sm then matches by timing: the address appears a few seconds before Steam reports that player's relay connection. It only links when exactly one player fits, and waits about 25 seconds before deciding. An exact match always replaces a timing match.

The address is used only to look up the player's rough location; it's never shown.

If two players happen to use the same relay connection, their ping checks can't be told apart by size and timing. With relay header reading on, each check is still matched exactly; without it, ds3sm holds back new ping samples for both until that ends (a `shared relay` note says so).

Steam doesn't always say when it relays a connection, so ds3sm treats a player as relayed if any of the signs in `via` appear. To choose which signs count, use for example `--relay-detect F,L`. All four are always recorded in the session log.

## Troubleshooting

| Problem | Fix |
|---|---|
| `Steam: SteamAPI_InitFlat failed` | Make sure Steam is running and you're logged in. |
| `ETW kernel UDP trace: needs administrator` | Run the terminal as administrator. |
| Steam says the game is already running | Close `ds3sm` before starting the game. Always start the game first. |
| No players listed | You need to be in a multiplayer session (summoned, summoning or invaded). |
| Ping column empty | Run `probe` and include its output when you report the issue. |
| `relay header reading: paused (heavy traffic)` | Your PC is receiving a lot of data (a download, say). Reading relay headers pauses to keep the cost low and tries again 30 seconds later. |
| `relay header reading: off` with a note at startup | Windows Packet Monitor couldn't start (it needs Windows 10 version 2004 or later and an administrator terminal). Everything else works; relayed players are then placed from their direct stream only, and very high pings can read too low. Run `ds3sm relay-header-test` to check it. |
| Packet Monitor still running after ds3sm was closed forcibly | Run `pktmon stop` and `pktmon filter remove` in an administrator terminal. |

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
