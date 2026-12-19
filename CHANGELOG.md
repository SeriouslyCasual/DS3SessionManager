# Changelog

## 0.1.0-beta.2 (2026-12-19): first public beta

The first public release: one zip with a `ds3sm` folder, no installer. Its build line, under Settings, About, reads `0.1.0-beta.2`. How to install, use and remove it is in the [user guide](guides/user-guide.md).

What it does at this release:

- Lists the players connected to you in Dark Souls III: Steam name and, with "Read the game" on, character name, side, soul level, equipment and stats.
- For each player: typical ping, jitter, the share of checks with no reply, an "unstable" mark, the last minute of ping, and whether the connection is direct, through a Steam relay or on Steam's TCP fallback.
- Shows each player's country and province/state, from the data files in the `geo` folder.
- Shows your own connection beside the players', and the likely cause when several players stall at once. A thorough check tests your connection on request.
- Keeps blocked players out with Windows Firewall rules: players you blocked on Steam and players on ds3sm's own block list. Temporary Steam blocks that ds3sm reminds you to remove. Marks players who have probably blocked you.
- Remembers the players you met: names used, when you met, your notes and tags, and accounts that play copies lent by the same Family Sharing lender.
- Two optional game actions: leaving the current session, and making the game read its block list again (also by itself when your Steam block list changes; on at first). A leave goes through the game when it is ready, otherwise by the firewall.
- One switch, "Read the game", turns off reading the game and both game actions.
- An optional overlay over the game in a borderless or ordinary window (off at first).
- Toasts, optional alert sounds and optional hotkeys.
- Optional borderless game window and highest refresh rate in fullscreen.
- A problem report zip, made on request and kept on your PC.
- Everything stays on your PC; nothing is uploaded.

### Known limits

See [Known limits](guides/user-guide.md#known-limits) in the user guide.
