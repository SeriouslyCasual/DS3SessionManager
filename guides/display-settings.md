# Display and driver settings for the lowest input delay

ds3sm changes none of the graphics driver settings below; they are yours to set. Its own two settings are under Settings, Game: **Borderless game window** and **Highest refresh rate in fullscreen** (`borderless` and `max_refresh` in the settings file `ds3sm.toml`).

Dark Souls III runs at 60 frames per second at most. What you can change is how long a finished frame waits before it reaches the screen. Three things decide that: how the game's window is shown, whether frames wait for the monitor (V-Sync), and the monitor's refresh rate.

## 1. Pick the display mode for your Windows version

| Your Windows | Use | Why |
|---|---|---|
| Windows 11, version 22H2 or newer | A borderless window, with ds3sm's **Borderless game window** setting | Windows sends the frames straight to the display, as in fullscreen, and switching to other windows is instant. |
| Windows 10, or Windows 11 before 22H2 | The game's own **fullscreen** mode, with ds3sm's **Highest refresh rate in fullscreen** setting | A borderless window is mixed with the desktop on these versions, which adds delay. Fullscreen does not have that delay. |

To see your version: press Win+R, type `winver`, press Enter.

Set up as below, the two modes are equally fast. Measured on Windows 11 at 240 Hz, a finished frame reached the display in about 0.4 ms in both, with every frame sent straight to the display. The difference is convenience: borderless switches windows instantly, fullscreen blanks the screen for a moment each time you return to the game. On Windows 11 22H2 or newer there is therefore no reason to prefer fullscreen.

### Borderless (Windows 11, 22H2 or newer)

1. In the game: Options, Graphics, set the screen mode to **Windowed** and the resolution to your monitor's own resolution.
2. In ds3sm: Settings, Game, turn on **Borderless game window**. It keeps the game borderless while ds3sm runs. (Built from source: `ds3sm-cli borderless on`.)
3. Restart the game once. ds3sm turns on Windows' "Optimizations for windowed games" for Dark Souls III if nothing was set, and Windows reads that setting when the game starts.
4. Keep your desktop at the monitor's highest refresh rate (Windows Settings, System, Display, Advanced display).

### Fullscreen (Windows 10, or Windows 11 before 22H2)

1. In the game: Options, Graphics, set the screen mode to **Fullscreen** at your monitor's own resolution.
2. In ds3sm: Settings, Game, turn on **Highest refresh rate in fullscreen**. It works while ds3sm runs. Leave the borderless setting off.

In fullscreen the game sets the monitor to 60 Hz, and does so again every time you return to it. The ds3sm setting switches the monitor back to its highest rate as soon as the game is in front. The screen goes black for a moment each time you return to the game; that is the monitor changing its rate, first by the game and then by ds3sm. It works with any graphics card. The desktop's own rate is put back when the game closes, the setting is turned off, or the monitor stops.

## 2. Graphics driver settings

These apply to either mode. Set them for Dark Souls III only (a program profile) if you don't want them for every game.

### NVIDIA (NVIDIA Control Panel, Manage 3D settings)

| Setting | Value |
|---|---|
| Vertical sync | Off |
| Low Latency Mode | On |
| Power management mode | Prefer maximum performance |
| Max Frame Rate | Off |
| Preferred refresh rate | Highest available |
| G-SYNC (Set up G-SYNC page) | Off for the lowest delay; see "Tearing" below |

### AMD (AMD Software, Gaming, Graphics)

| Setting | Value |
|---|---|
| Wait for Vertical Refresh | Always off |
| Radeon Anti-Lag | Enabled |
| Radeon Chill | Disabled |
| Radeon Enhanced Sync | Disabled |
| Frame Rate Target Control | Disabled |
| AMD FreeSync | Off for the lowest delay; see "Tearing" below |

### Intel (Intel Graphics Software, or Arc Control)

Turn vertical sync off for the game and leave any frame limiter off. The names differ between driver versions.

The AMD and Intel names above come from those programs' current menus and have not been checked on AMD or Intel hardware.

## 3. Windows settings

| Setting | Where | Value |
|---|---|---|
| Game Mode | Settings, Gaming, Game Mode | On |
| Hardware-accelerated GPU scheduling | Settings, System, Display, Graphics, default graphics settings | On, if your graphics card offers it |
| Optimizations for windowed games (Windows 11, 22H2 or newer) | Same page | On. ds3sm turns it on for Dark Souls III by itself when nothing is set. |
| Refresh rate | Settings, System, Display, Advanced display | The highest your monitor has |

## 4. Tearing: the trade-off

With V-Sync and G-SYNC or FreeSync off, a new frame is shown the moment it is ready, even in the middle of the monitor's refresh. That is the lowest delay, and it can show as a horizontal "tear" line. This is the same in the borderless window and in fullscreen.

- At 60 Hz a tear stays on screen for about 17 ms and is easy to see.
- At 240 Hz it stays for about 4 ms, and most players no longer notice it. At 120 or 144 Hz it is in between.

So the higher your monitor's refresh rate, the less this costs. If tearing bothers you on a 60 Hz monitor, turn G-SYNC or FreeSync on (with a compatible monitor) rather than V-Sync: it removes tearing for a much smaller delay than V-Sync adds.

## 5. Checking that it worked

- Built from source only: `ds3sm-cli borderless status`, with the game running, shows the game's window, the monitor's resolution and refresh rate, and the Windows settings above.
- If your monitor has an on-screen display with the current refresh rate, it should show the highest rate while you play.
- For a measurement, the free tool PresentMon reports how frames are shown. Run it as administrator with the game in front, for example `.\PresentMon-2.6.0-x64.exe --process_name DarkSoulsIII.exe --timed 10 --terminate_after_timed --output_file presentmon.csv`, and look at these columns of the file:
  - `PresentMode`: `Hardware: Independent Flip` means frames go straight to the display.
  - `AllowsTearing` 1 and `SyncInterval` 0 mean frames don't wait for the monitor.
  - `MsUntilDisplayed`: the time from a finished frame to the screen. Around half a millisecond is what a good setup shows.
