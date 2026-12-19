<p class="kicker">The tool</p>

# How it works

ds3sm is a free Windows program that runs beside Dark Souls III. For each player in your session it shows their ping, jitter, lost replies, country and province/state, and whether the connection is direct or goes through a Steam relay. This page says, at the level of the [README](https://github.com/SeriouslyCasual/DS3SessionManager#readme), what it reads and what each number means. The [user guide](https://github.com/SeriouslyCasual/DS3SessionManager/blob/main/guides/user-guide.md) covers every page and setting.

<figure class="fig">
<a href="figures/app-session-alerts.png"><img src="figures/app-session-alerts.png" alt="The Session page with alert lines under several rows and a notice that three players stalled together."></a>
<figcaption>The Session page with alerts. The players in this page's pictures are invented.</figcaption>
</figure>

## What it reads

ds3sm reads three things on your PC:

1. **Your Steam client.** Which players you are connected to, whether each connection is active, whether Steam says it is relayed, and who owns a player's copy of the game when it is a shared one.
2. **Windows' own network records.** Windows keeps the time and size of the packets the Steam client sends and receives, and ds3sm reads those. Reading them, and adding firewall rules, is why it needs administrator rights.
3. **The running game,** while "Read the game" is on (it is on at first). ds3sm reads the game's memory for character names, levels, equipment and stats.

Two optional actions change the running game: leaving a session and making the game read its block list again. One switch, "Read the game", turns the reading and both actions off; ds3sm then only watches the network. It never changes the game's files. With those functions on, ds3sm writes to the game, which carries inherent risk, the same as any third-party tool that modifies the game.

## How each number is calculated

**Ping.** Steam checks every connection about twice a second: it sends a small request and the other side answers. ds3sm times each check from request to answer. Through a relay, this is the full round trip to the other player and back, not just to the relay. The window shows the typical ping; the Details panel adds the lowest and highest.

**Jitter.** The other player's game sends updates several times a second. ds3sm measures how unevenly they arrive (the RFC 3550 method). An **unstable** mark appears when the jitter is above 20 ms or more than 5% of checks got no reply.

**Lost replies.** The share of Steam's checks that got no answer.

**Direct or relayed.** Steam does not always say when it relays a connection, so ds3sm also judges this from the connection itself. It shows which relay site is in use.

**Steam's TCP fallback.** When a connection keeps failing, Steam can move it to a direct TCP link. ds3sm follows it and marks the path `tcp`. Movement usually looks choppier on this path than on a normal connection with the same ping ([E3](experiments/e3.md)).

## Place and distance

- ds3sm looks places up in a free offline database (DB-IP) in its own folder, so no lookup leaves your PC.
- It shows each player's place as **country and province/state only**, and the site of the Steam relay in use.
- It labels places that belong to a network rather than a player, such as a VPN.
- Using your approximate location (set in Settings, or estimated from your own connection), it compares each ping with the fastest physically possible one for the distance (about 10 ms per 1,000 km) and marks pings far above it. Around twice the minimum is typical for long paths ([E5](experiments/e5.md)).

## How accurate it is

Against packet captures, ds3sm's ping differed from the capture's by a median of at most 0.04 ms on every path tested, and its jitter by a few thousandths of a millisecond ([E2](experiments/e2.md), [E3](experiments/e3.md)). The measurement itself used under 1% of one CPU core ([E8](experiments/e8.md)); that figure is from the research build, a command-line program, before the window existed.

## Privacy

- No account, no telemetry, no updater; ds3sm uploads nothing.
- Everything it keeps (run files, the player history, the block list, your settings) stays in its own folder on your PC.
- Its own network traffic is limited to small connection checks; the user guide lists them.

## What else it does

<figure class="fig">
<a href="figures/app-blocks.png"><img src="figures/app-blocks.png" alt="The Blocks page: a temporary block, a ds3sm block, Steam blocks and a linked account in one table."></a>
<figcaption>The Blocks page.</figcaption>
</figure>

- **Blocking.** It keeps players you blocked on Steam, or on ds3sm's own block list, out of your world with Windows Firewall rules, which it removes when it stops. It reminds you of temporary Steam blocks, and marks players who have probably blocked you.
- **Player history.** It remembers the players you met: when, under which names, with your notes and tags, and which accounts play copies lent by the same Family Sharing lender.

<figure class="fig">
<a href="figures/app-connection.png"><img src="figures/app-connection.png" alt="The Connection page: a steady connection, a graph of the last five minutes and the result of a thorough check."></a>
<figcaption>The Connection page: your own connection beside the players'.</figcaption>
</figure>

- **Your own connection.** It measures your own link beside the players' and names the likely cause when several players stall at once, so you can tell whether a lag spike is on your side.

<figure class="fig">
<a href="figures/app-overlay.png"><img src="figures/app-overlay.png" alt="The overlay: one line per player with level and ping, and three alerts under the list."></a>
<figcaption>The optional overlay over the game.</figcaption>
</figure>

- **Overlay, sounds and hotkeys.** An optional list of the players over the game, in a window of its own, with optional alert sounds and hotkeys.
- **Game window.** An optional borderless game window, and the highest refresh rate in fullscreen.
