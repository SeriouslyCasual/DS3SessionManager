# ds3sm user guide

This guide is for the beta build `0.1.0-beta.2`, the first public beta.

## What ds3sm is

ds3sm (DS3SessionManager) is a Windows program that runs beside Dark Souls III. While you play, it shows who you are connected to: their Steam name and character, their ping, jitter and lost replies, whether the connection is direct or through a Steam relay, and their country and province/state. It can keep players you have blocked out of your world, and it remembers the players you met.

It also has an optional overlay (lists player connections directly over your game window) and two optional game actions: leaving the current session, and making the game read its block list again.

This is a beta. Some things will be rough. Please report what looks wrong (see [Reporting a problem](#reporting-a-problem)).

ds3sm is not affiliated with FromSoftware, Bandai Namco or Valve.

## Requirements

- Windows 10 version 2004 or later, or Windows 11, 64-bit.
- Administrator rights. Windows asks for them each time ds3sm starts: timing network packets and adding firewall rules need them.
- For the "Borderless game window" option: Windows 11 version 22H2 or later. On older versions the option works, but the game's own fullscreen mode is the more responsive choice.

Nothing else needs to be installed.

## Download, check and unpack

The download is one zip file. It holds one folder, `ds3sm`, with:

- `ds3sm.exe`, the program,
- `steam_api64.dll`, Steam's library, which the program needs beside it,
- `LICENSE`, `THIRD_PARTY_NOTICES.txt` and `THIRD_PARTY_LICENCES.txt`,
- `geo\`, four data files for places and network types (see [Updating the geo files](#updating-the-geo-files)).

There is no installer.

### Check the download

The program is not signed. To make sure the zip is the one published, compare its SHA-256 checksum with the value on the release page. Open PowerShell in the folder where the zip is (in File Explorer, right-click an empty spot in the folder and choose **Open in Terminal**; on Windows 10, hold Shift, right-click and choose **Open PowerShell window here**) and run:

```powershell
Get-FileHash -Algorithm SHA256 .\ds3sm-0.1.0-beta.2-win64.zip
```

The `Hash` line must match the value on the release page (capital or small letters do not matter). If it does not, do not use the file.

### Unpack

1. Right-click the zip and choose **Extract All**.
2. Choose a folder of your own, for example `C:\Users\<you>\Games`. The `ds3sm` folder is created inside it.

Keep these points in mind:

- ds3sm keeps all its data in its own folder, so it must be able to write there. Do not unpack it into Program Files.
- ds3sm runs with administrator rights and loads `steam_api64.dll` from its own folder. Keep the folder somewhere only you can write to, such as a folder in your own user profile.
- Do not run ds3sm from inside the zip. Keep the files together: `ds3sm.exe` needs `steam_api64.dll` and the `geo` folder beside it.

## First start

1. Double-click `ds3sm.exe`.
2. If Windows shows "Windows protected your PC", choose **More info**, then **Run anyway**. This appears because the program is not signed.
3. Windows asks whether to let ds3sm make changes to your device. Choose **Yes**. If you choose **No**, nothing starts and no message appears.
4. The first time, ds3sm shows a "Before you start" card. Nothing is watched and the game is not opened until you press **Start monitoring**.
5. Start Dark Souls III. ds3sm waits for the game and lists players as they connect.

If your antivirus blocks or removes `ds3sm.exe`: the program is not signed and reads the game's memory, which some antivirus programs flag. Check the SHA-256 first, then decide whether to allow it.

![The "Before you start" card with the "Read the game" switch and the Start monitoring button](images/first-start.png)

The players in this guide's pictures are invented.

The card says what ds3sm does on your PC. Its parts:

- **Read the game** (on at first). On: ds3sm reads the game's memory for characters, levels and equipment, shows the game's own item icons from your installed game's files, and may use the two game actions. Off: the network-only view, in which ds3sm neither reads nor changes the game. You can change it later under Settings, Game. See [Game access and risk](#game-access-and-risk).
- **Player places** says which place database is in the `geo` folder.

After the first start, monitoring starts by itself each time you open ds3sm.

When the game closes, ds3sm waits for it to start again. Close the ds3sm window to quit. Only one ds3sm runs at a time: starting it again brings the open window to the front.

If ds3sm cannot start, it says so in a message box. The details are in `crash.log` in the ds3sm folder.

## The main window

The tabs at the top are **Session**, **Players**, **Blocks** and **Connection**. The gear opens **Settings**. The **Leave** button is in the top bar (see [Leaving a session](#leaving-a-session)).

The footer shows your own connection: "steady" or "unsteady", and the typical answer times of your router and of a Valve relay.

### Session page

One row per player connected to you.

![The Session page with four players, two of them through a Steam relay, and one still connecting](images/session.png)

| Column | What it shows |
|---|---|
| Player | The character name and Steam name (with "Read the game" on; otherwise the Steam name). An icon shows the player's side (host, phantom, invader); point at it for the name of the side. The soul level is beside the name. |
| Place | The player's country and province/state, from the place database. |
| Ping | The typical ping in milliseconds. It is highlighted from 150 ms and shown in red from 283 ms (approximately 283 ms is the cut off for when you are no longer able to catch rolls). An **unstable** mark under it means the jitter is above 20 ms or more than 5 % of checks got no reply. |
| Jitter, Lost | Only with Detailed rows: how much the timing varies, and the share of checks with no reply. |
| Last 60 s | Only with "Simple + graph" rows: the last minute of ping. |
| Path | `direct`, `relay` (with the Steam relay's site code), or `tcp` when Steam has moved the connection to its TCP fallback. `waiting` while the player is still connecting. |

A dash (`–`) means the value is not known yet. ds3sm shows nothing rather than guess.

Under a row, a coloured line means something needs your attention, for example a blocked player, a player who has probably blocked you, or no data arriving. Small labels under the place, such as **VPN**, **shared copy** or **note**, explain themselves when you point at them.

![The Session page with alert lines under the rows and a notice that several players stalled together](images/session-alerts.png)

Click a row to expand it (equipment and stats, with "Read the game" on). The **…** button or a right-click opens the player's menu: **Open Steam profile**, **Copy Steam ID**, **Edit note**, **Tags**, **Details**, **Block** or **Unblock**, and **Temporary block**.

**Details** opens a panel at the right with three tabs: **Connection** (every figure), **Character** (what the game says about the character) and **History** (earlier meetings, names used, your note and tags).

![The Details panel open beside the Session page, on its Connection tab](images/session-details.png)

### Players page

Everyone ds3sm has met, from its player history. Search by name, filter, and open a player's details.

![The Players page: Steam name, last character, tags, last met and times met](images/players.png)

### Blocks page

Every block in one table. See [Blocking](#blocking).

### Connection page

Whether your own connection is steady, and the likely cause when several players stall at the same moment. **Am I lagging?** runs a thorough check of your router and Valve relays, about 10 seconds.

![The Connection page: a steady connection, the last five minutes and the result of a thorough check](images/connection.png)

## Blocking

![The Blocks page with a temporary block, a ds3sm block, Steam blocks and a linked account](images/blocks.png)

**Block** in a player's menu puts them on ds3sm's own block list. A toast confirms it, with **Undo** and **Add note**.

With **Enforce blocks** on (Settings, Blocking; on at first), ds3sm keeps blocked players out with Windows Firewall rules. This applies to players on ds3sm's list and to players you have blocked on Steam.

- A block that existed before the player connected cuts the connection at once.
- A block you make while you are connected to that player applies once the session with them has ended. From then on they are kept out.
- The rules are named `ds3sm-block` and are removed when ds3sm closes.

**Temporary block** is a normal Steam block that ds3sm keeps track of, so you remember to remove it later. Steam lets no program block anyone, so ds3sm opens the player's Steam profile and you block them there. It needs the game running.

The Blocks page lists the kinds of block: **ds3sm**, **Steam**, **Temporary**, **Linked** (an account linked to one you blocked, for example through the same Family Sharing lender), **Connection** (a connection ds3sm keeps blocked; the row names the player it was recorded for) and **Probably blocked you** (players whose sessions kept ending at once). The **In the game** column says whether a Steam block has reached the game's own copy of the list. The game reads that list about every 5 minutes; "Refresh the game's block list" makes the game read it now (see below).

Under Settings, Blocking, Advanced: **Block back** also cuts a player who has probably blocked you, for the rest of the run (off at first). **Remember who blocked you** keeps those marks between runs (off at first).

## Leaving a session

Press **Leave** in the top bar, then **Confirm leave** within 3 seconds.

- When the game is ready, ds3sm leaves through the game's own leave.
- Otherwise, or with "In-game leave" or "Read the game" off, it leaves by the firewall: Steam's multiplayer traffic is blocked until the session has dropped, at most 45 seconds. Steam stays signed in. Steam voice chat and Remote Play stop for that time too. These rules are named `ds3sm-leave` and are removed afterwards.

The Leave hotkey, if you set one, leaves at once, without the second press.

![Settings, Actions: Leave session, Refresh the game's block list and the action log](images/settings-actions.png)

Settings, Actions holds the two game actions:

- **Leave session**, with its **In-game leave** switch (on at first).
- **Refresh the game's block list**, with **Refresh now** and an **Automatic** switch (on at first). Automatic makes the game read its block list again when your Steam block list changes.

Both need "Read the game". The page also keeps an action log, and says why the actions are off when they cannot run.

## The overlay

The overlay is off at first. To use it, open Settings, Overlay and switch on **Show the overlay**.

![The overlay: one line per player, with alerts under the list](images/overlay.png)

- It is a small list of the players in a window of its own over the game. Nothing is added to the game.
- It shows over the game only in a borderless or ordinary window, not in the game's own fullscreen mode. The page offers **Turn on borderless** for this.
- You can choose its corner, size, opacity, what each line shows, which alerts appear on it, and its colours, and save looks as profiles.

## Alerts, sounds and hotkeys

**Toasts** appear at the bottom right of the window. Settings, Alerts switches each kind on or off (all on at first): blocked player connected, probably blocked you, game warnings, thorough check finished. The answer to something you did yourself, like a block with its Undo, always shows.

**Sounds** for safety alerts and lag alerts are off at first. They also play while the window is minimised.

**Hotkeys** are off at first. Switch them on under Settings, Hotkeys, then choose the suggested keys or set your own. The functions: Leave session, Expand player 1 to 5, Details of player 1 to 5, Refresh the game's block list, Thorough check, Show or hide ds3sm, Show or hide the overlay, Close the panel. **Active** sets whether the keys count only while the game or ds3sm is in front, or everywhere. The game receives these keys too.

## Settings worth knowing

ds3sm saves every change at once in `ds3sm.toml` in its folder.

- **Display**: **Player rows** (Simple, Simple + graph, Detailed), **Lead with** (character name or Steam name), **Size** (Ctrl + and Ctrl − also work).
- **Game**:
  - **Borderless game window** keeps the game borderless on its monitor while ds3sm runs. Set the game to windowed mode at your monitor's resolution first. On Windows 11 22H2 or later it also turns on Windows' "Optimizations for windowed games" for Dark Souls III if nothing is set for it; that counts from the game's next start.
  - **Highest refresh rate in fullscreen**: in its own fullscreen mode the game sets your monitor to 60 Hz. With this on, ds3sm switches the monitor to its highest rate whenever the game is in front. The screen goes black for a moment at each switch.
  - **Display settings guide** opens the [display settings guide](display-settings.md).
  - **Read the game** (see [Game access and risk](#game-access-and-risk)). A change takes effect when ds3sm starts again; a **Restart ds3sm** row appears for it.
  - **Find shared copies** (on at first) shows when a player's copy of the game is lent by another account through Steam Family Sharing, from Steam's own answer when the player joins.
  - **Show the game's icons** (on at first) uses the game's own pictures, read from your installed game's files.
- **Blocking**: **Enforce blocks** (on at first).
- **Data**: **Home location** (your latitude and longitude, for distances; left empty, it is estimated from your connection at each start), **Player places**, **Delete old run files** (30 days at first), **Data folder**, **Settings file**, **Problem report**.
- **About**: the build line, for example `0.1.0-beta.2`.

## Game access and risk

While Dark Souls III runs, ds3sm reads the game's memory to show characters, levels and alerts. Two optional actions change the running game: leaving a session and refreshing the block list. One switch, "Read the game", turns all of this off; ds3sm then only watches the network. It never changes the game's files.

The block-list refresh also runs by itself when your Steam block list changes (on at first). Each of the two actions can be switched off on its own under Settings, Actions.

With those functions on, ds3sm writes to the game. That carries inherent risk, the same as any third-party tool that modifies the game. Use ds3sm at your own risk.

The "Borderless game window" option changes the game's window from outside the game, not the game's memory.

## Your data and privacy

ds3sm reads Steam's own session information and network timing on your PC, and, with "Read the game" on, the game's memory. Everything it keeps stays in its folder on your PC. It has no account, no telemetry and no updater, and it uploads nothing.

Its own network traffic is limited to small checks: of your router and of the Steam relay Steam itself uses, while the game runs; of Valve relays, during a thorough check you start; and a few test packets when monitoring starts, sent to an address reserved for testing that no network forwards. Links you click (a Steam profile, the display settings guide) open in Steam or your browser.

What it keeps, all in the ds3sm folder:

| File or folder | What it holds |
|---|---|
| `ds3sm.toml` | Your settings, including a home location if you typed one. |
| `ds3sm-actions.toml` | The two action switches. |
| `runs\<number>.sqlite` | One run file per monitoring run: the Steam names and Steam IDs of the players you met, your own Steam ID, the connection figures, the players' rough places, and (with "Read the game" on) what was read about their characters. Run files older than 30 days are deleted at start (Settings, Data). |
| `runs\players.sqlite` | The player history: when you met each player, the names they used, rough places, your notes and tags, links between accounts, and ds3sm's block list. Never deleted by ds3sm. |
| `runs\exit_index.sqlite` | A small index ds3sm uses for some of the marks on a row. Keep it private. |
| `runs\actions-log.tsv` | The action log. |
| `runs\borderless_state.txt` | The game window's original frame and place, while "Borderless game window" is on. |
| `reports\` | Problem reports you made. |
| `crash.log`, `crash.log.old`, `crash.new` | Errors, if ds3sm ever stopped on one. |
| `geo\` | The place and network data files. |

## Updating the geo files

The `geo` folder holds four files:

| File | Source |
|---|---|
| `dbip-city-lite.mmdb` | DB-IP "IP to City Lite", MMDB format |
| `dbip-asn-lite.mmdb` | DB-IP "IP to ASN Lite", MMDB format |
| `x4b-vpn-ipv4.txt` | X4BNet lists_vpn, `output/vpn/ipv4.txt` |
| `x4b-datacenter-ipv4.txt` | X4BNet lists_vpn, `output/datacenter/ipv4.txt` |

The files in the zip are DB-IP's November 2026 release and the X4BNet lists of the same month. ds3sm has no updater and downloads nothing. To use newer files:

1. Close ds3sm.
2. Download the newer files from the sources listed in `THIRD_PARTY_NOTICES.txt` (DB-IP: https://db-ip.com/db/lite.php; X4BNet: https://github.com/X4BNet/lists_vpn). DB-IP files come as `.gz`; unpack them with a tool such as 7-Zip.
3. Rename each file to the name in the table above and replace the old one in the `geo` folder.
4. Start ds3sm.

The DB-IP data is under the Creative Commons Attribution 4.0 licence: IP Geolocation by DB-IP (https://db-ip.com). The X4BNet lists are under the MIT licence.

MaxMind's GeoLite2 City database is often more accurate. It needs your own free MaxMind account; Settings, Data, **Player places** says how to add it.

## Updating ds3sm

1. Close ds3sm.
2. Unpack the new zip somewhere else.
3. Copy `ds3sm.exe`, `steam_api64.dll`, `LICENSE`, `THIRD_PARTY_NOTICES.txt` and `THIRD_PARTY_LICENCES.txt` from the new folder into your ds3sm folder, replacing the old ones. Copy the new `geo` files too if they are newer than yours.
4. Keep everything else: `ds3sm.toml`, `ds3sm-actions.toml`, the `runs` and `reports` folders.
5. Start ds3sm and check the build line under Settings, About.

## Known limits

- Some figures are missing for a while after a player joins (shown as `–`). ds3sm shows nothing rather than guess.
- Places come from the database in the `geo` folder and can be wrong, especially for VPN and mobile connections.
- Shared copies are recognised only for players who join while ds3sm runs. For players already in the session when ds3sm started, it shows nothing.
- A block made while you are connected to that player applies only once the session with them has ended.
- A leave by the firewall takes up to 45 seconds and pauses Steam voice chat and Remote Play meanwhile.
- A Steam block reaches the game's own block list within about 5 minutes, unless the block-list refresh runs.
- A temporary block needs the game running.
- The overlay cannot be shown over the game's own fullscreen mode.
- The borderless window is as responsive as fullscreen only on Windows 11 version 22H2 or later.
- Windows and the Steam version of Dark Souls III only (Linux version coming soon... maybe xD).
- A command-line program, `ds3sm-cli`, exists for those who build ds3sm from source; it is not in the zip and this guide does not cover it.

## Removing ds3sm

1. If you used "Borderless game window": while the game is running, switch it off under Settings, Game. The game's window gets its frame back. ds3sm does not do this when it closes.
2. Close ds3sm. Closing it removes its firewall rules.
3. Delete the `ds3sm` folder. Everything ds3sm keeps is inside it (see [Your data and privacy](#your-data-and-privacy)).

Outside the folder, ds3sm may have left:

- **One Windows graphics setting**, only if you switched "Borderless game window" on, on Windows 11 22H2 or later, and nothing was set for the game before: "Optimizations for windowed games" turned on for Dark Souls III. ds3sm does not remove it. It is the same per-game setting Windows shows under Settings, System, Display, Graphics.
- **Firewall rules**, only if ds3sm was ended by force (Task Manager, a crash, a power cut). Starting ds3sm again removes them. To remove them without ds3sm, open a Command Prompt as administrator and run:

  ```
  netsh advfirewall firewall delete rule name=ds3sm-block
  netsh advfirewall firewall delete rule name=ds3sm-leave
  ```

  "No rules match the specified criteria" is the normal answer when nothing was left.
- **A temporary file** named `ds3sm-pktmon-<number>.etl` in your Windows temp folder (`%TEMP%`). ds3sm deletes it when it closes. One left by a forced end is deleted the next time ds3sm starts monitoring; you can also delete it yourself while ds3sm is closed.

If multiplayer stops working after ds3sm was ended by force, start ds3sm once and close it normally, or restart Windows and run the two `netsh` lines above.

## Reporting a problem

Report problems as an issue at <https://github.com/SeriouslyCasual/DS3SessionManager/issues>, in words: what happened, what you expected, the steps, the build line from Settings, About, your Windows version, and whether "Read the game" was on.

Settings, Data, **Export report** makes a zip in the `reports` folder with the build, your Windows version, the settings (without your home location), the logs and the latest run with players (**With last 7 days** adds every run of the last 7 days). Keep it for yourself.

## Licences

ds3sm is under the MIT licence (`LICENSE`). The fonts, data, Steam library and program libraries in the zip, with their licences and required notices, are listed in `THIRD_PARTY_NOTICES.txt` and `THIRD_PARTY_LICENCES.txt`.
