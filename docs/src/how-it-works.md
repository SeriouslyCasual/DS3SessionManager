<p class="kicker">The tool</p>

# How it works

ds3sm is a free Windows program that runs beside Dark Souls III. For each player in your session it shows their ping, jitter, packet loss, rough region, and whether the connection is direct or goes through a Steam relay. This page explains, at the level of the [README](https://github.com/SeriouslyCasual/DS3SessionManager#readme), where those numbers come from.

## What it reads

ds3sm never opens the game process and never changes game files or memory. It reads three things:

1. **Your Steam client.** It asks Steam which players you are connected to, whether each connection is active, and whether Steam says it is relayed.
2. **Windows' own network timing.** Windows records when each network packet is sent or received, and how big it is. ds3sm reads these records for the Steam client, which carries the game's peer-to-peer traffic. This needs an administrator terminal.
3. **A few bytes of connection information,** through Windows Packet Monitor (built into Windows): the IDs inside Steam's connection checks, and the small header a Steam relay server adds. It never reads the game's own data, and it can be turned off with `--no-relay-header`.

## How each number is made

**Ping.** Steam checks every connection about twice a second: it sends a small request and the other side answers. ds3sm times each check from request to answer, using the IDs inside the checks to match each answer to its own request. Through a relay, this is the full round trip to the other player and back, not just to the relay. The table shows the latest, typical (median) and worst-case (95th-percentile) ping.

**Jitter.** The other player's game sends an update about 12 times a second. ds3sm measures how unevenly those updates arrive (the RFC 3550 method). It reacts much faster than the ping: well below 1 ms on a home network, a few milliseconds through a relay.

**Loss.** The share of Steam's checks that got no answer.

**Direct or relayed.** Steam does not always say when it relays a connection. ds3sm looks for four signs: Steam's own flag, the traffic pattern, the network that owns the address, and a built-in list of Valve's relay addresses. Any one of them marks the player as relayed. It also shows which relay site is in use.

**Steam's TCP fallback.** When a connection keeps failing, Steam can move it to a direct TCP link. ds3sm follows it and reads Windows' own measurements of that link. Movement usually looks choppier on this path than on a normal connection with the same ping ([E3](experiments/e3.md)).

## Region and distance

- ds3sm looks up locations in a free offline database (DB-IP), so nothing is sent to any website.
- It shows each player's rough location as **country and province/state only**, and separately the location of the Steam relay in use.
- It labels addresses whose location is the network's rather than the player's: VPNs (`vpn`), datacenters (`dc/vpn`) and satellite providers (`sat`).
- With your approximate location, it shows the distance and the **fastest physically possible ping** for it (about 10 ms per 1,000 km), and how many times above that the real ping is. Around twice is typical for long paths ([E5](experiments/e5.md)); much higher suggests a long route, a relay or a VPN.

## How accurate it is

Against packet captures, ds3sm's ping differed from the capture's by a median of at most 0.04 ms on every path tested, and its jitter by at most 0.007 ms ([E2](experiments/e2.md), [E3](experiments/e3.md)). It uses under 1% of one CPU core ([E8](experiments/e8.md)).

## Privacy

- Other players' IP addresses are never shown and never sent anywhere.
- Session logs stay on your PC. The export command replaces Steam IDs with random-looking codes and shortens addresses.
- No accounts, no telemetry.

## What it does not do

- It does not inject anything into the game or read its memory.
- It does not change your connection or anyone else's.
- It does not guess: a value it cannot measure is shown as `-`.

For installation, options and every column of the table, see the [README](https://github.com/SeriouslyCasual/DS3SessionManager#readme).
