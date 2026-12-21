# waysuspend — freeze unfocused apps on Wayland to save battery

[![CI](https://img.shields.io/github/actions/workflow/status/really-y/waysuspend/ci.yml?branch=main&style=for-the-badge)](https://github.com/really-y/waysuspend/actions)
[![Rust](https://img.shields.io/badge/lang-Rust-orange?style=for-the-badge)](https://github.com/really-y/waysuspend)
[![Wayland](https://img.shields.io/badge/Wayland-sway%20%7C%20KDE%20%7C%20Hyprland%20%7C%20niri%20%7C%20labwc-blue?style=for-the-badge)](#supported-desktops)

**waysuspend automatically suspends (freezes) applications whose window is
not focused on Linux — on Wayland and X11 — so background browsers, chat
apps and IDEs stop burning CPU, GPU and battery. When you switch back, the
app continues exactly where it left off.**

- Works on **sway, KDE Plasma (KWin), Hyprland, niri, labwc, river, wayfire** and any **X11** window manager
- Frees CPU for the app you're using: **2.3× more work** for the focused app with busy apps in the background
- Cuts a busy unfocused app's CPU use by **~90 %**; the daemon itself uses **4 MB RAM** and **0 wake-ups** when idle
- **Game mode**: while a game is focused, background apps are frozen at once, so the game doesn't share the GPU and CPU with them; optionally the power profile is switched to `performance`
- Never leaves an app frozen: crash-safe, PID-reuse-safe, never stops your compositor
- A single Rust binary, no GTK or Python; reads existing xsuspender config files unchanged

## Contents

[How it works](#how-it-works) · [Supported desktops](#supported-desktops) ·
[Install](#install) · [Quick start](#quick-start) · [Configuration](#configuration) ·
[Game mode](#game-mode) · [Autostart](#autostart) ·
[Comparison](#comparison-with-similar-tools) ·
[Benchmarks](#benchmarks) · [FAQ](#faq)

## How it works

1. waysuspend asks your compositor which window is focused and which
   process owns it (sway IPC, Hyprland IPC, niri IPC, a KWin script,
   `wlr-foreign-toplevel-management`, or EWMH on X11).
2. When a window that matches one of your rules loses focus, waysuspend
   waits `suspend_delay` seconds and sends its process (and, optionally,
   its child processes) `SIGSTOP`. A stopped process uses **no CPU** and
   submits **no GPU work**.
3. When the window gets focus again, waysuspend sends `SIGCONT`
   immediately (~4 ms on Wayland). Apps can also be woken periodically
   (`resume_every`) so chat clients keep receiving messages.

## Supported desktops

| Desktop / compositor | Backend | Window → process |
|---|---|---|
| **sway** | i3-ipc (`$SWAYSOCK`) | exact PID, incl. XWayland apps |
| **KDE Plasma** 5.27 / 6 (KWin) | KWin script ↔ D-Bus | exact PID |
| **Hyprland** | event socket + `j/clients` | exact PID |
| **niri** | JSON event stream (`$NIRI_SOCKET`) | exact PID |
| **labwc, river, wayfire, hikari, Mir, COSMIC**, other wlroots compositors | `wlr-foreign-toplevel-management` | from app_id (heuristic) |
| **X11** (any EWMH window manager: Xfce, i3, Openbox, …) | EWMH | exact PID (`_NET_WM_PID`) |
| GNOME on Wayland | — (Mutter exposes no such protocol) | XWayland apps only |

The backend is detected automatically (`waysuspend --list-backends`).

## Install

From source (Rust 1.89+, no C libraries needed):

```bash
git clone https://github.com/really-y/waysuspend
cd waysuspend
make
sudo make install PREFIX=/usr   # binary, man page, example config, systemd unit
```

Or only the binary: `cargo install --path .`

Build a subset of backends with cargo features (`x11`, `wlr`, `dbus`; the
sway, Hyprland and niri backends are always built), e.g. Wayland-only:
`cargo build --release --no-default-features --features wlr,dbus`.

## Quick start

```bash
cp /usr/share/doc/waysuspend/examples/waysuspend.conf ~/.config/
waysuspend --list-windows        # app_id, PID, CPU% and GPU% of every window, and the matching rule
waysuspend --verbose --dry-run   # see what would be suspended, without suspending
systemctl --user enable --now waysuspend.service
```

`--list-windows` output:

```
Backend: sway
    ID   PID     CPU%   GPU%  APP_ID     WM_CLASS (instance/class)  RULE      TITLE
    5    3512    94.9    3.1  firefox    firefox/firefox            Firefox   YouTube — Mozilla Firefox
*   6    3513     0.4    0.0  foot       foot/foot                  -         ~
```

## Configuration

`~/.config/waysuspend.conf` (an existing `~/.config/xsuspender.conf` is
used if present — the format is the same). Each section is a rule;
`[Default]` values are inherited:

```ini
[Default]
# Seconds to wait after the window loses focus
suspend_delay = 5
# Wake suspended apps every N seconds for M seconds (resume_every = 0: never)
resume_every = 50
resume_for = 5
# Only suspend when on battery (UPower / sysfs)
only_on_battery = true
auto_suspend_on_battery = true

[Firefox]
# Wayland app_id, X11 WM_CLASS or Flatpak ID; case-insensitive
match_app_id_contains = firefox
suspend_subtree_pattern = \/(firefox|plugin-container)
suspend_delay = 10

[Slack]
match_app_id_contains = slack
# Wake often to keep receiving messages
resume_every = 10
resume_for = 2
```

Other keys: `match_wm_name_contains` (window title), `match_wm_class_contains`,
`match_wm_class_group_contains`, `exec_suspend` / `exec_resume` (shell
scripts, e.g. to pause a VirtualBox VM), `send_signals`,
`downclock_on_battery`, and `game_mode` / `game_power_profile` (see
[Game mode](#game-mode)). See `man waysuspend` and the commented
[example configuration](data/waysuspend.conf).

## Game mode

Mark your games with `game_mode = true`. While a game window is focused,
waysuspend freezes every other app that matches a rule **immediately**
(no `suspend_delay`), **also on AC power** (`only_on_battery` is ignored)
and **without** `resume_every` wake-ups. A frozen browser tab playing
video or an idle Electron app submits no GPU work and uses no CPU, so the
game doesn't have to share: fewer frame drops and less stutter. (Video
memory the frozen apps have allocated stays allocated; close them if the
game runs out of it.)

```ini
[Steam games]
# Windows games run by Steam (Proton) have WM_CLASS steam_app_<id>;
# native Linux games have a name of their own
match_app_id_contains = steam_app_
game_mode = true
# Never freeze the game itself when it's unfocused
send_signals = false
# Optional: switch power-profiles-daemon while the game is focused
game_power_profile = performance
```

When you leave the game (focus another window or close it), the apps it
froze are resumed — or, if their own rule would keep them suspended
anyway (e.g. on battery), their normal timers start again. Alt-tabbing
between two games thaws nothing, and neither does focus briefly going to
no window at all (workspace switches, a game recreating its fullscreen
window): game mode waits 1.5 s before it ends. `game_power_profile`
switches the power profile (as `powerprofilesctl set performance` would)
and restores the previous one when game mode ends. `performance` and
`power-saver` are *held* through power-profiles-daemon, which drops the
hold by itself if waysuspend is killed, so the profile can't get stuck.
The profile governs the CPU and, on laptops that support it, the
firmware's power and cooling limits; it doesn't overclock the GPU.

The program that started the game (Steam, Lutris, a terminal, …) keeps
running even if it has a rule: stopping it could stop the game too. Apps
that open a window in the background during the game are frozen after 2 s.

Other ways to match games: `match_app_id_contains = gamescope` for
games run through gamescope; Wine and Lutris games often have a
WM_CLASS ending in `.exe` (careful: that matches every Windows program).
`waysuspend --list-windows` shows game rules as `Name (game)` and the
GPU% of every window, so you can see what's eating your GPU.

For a game no rule matches, toggle game mode for the focused window by
hand — `waysuspend --toggle-game-mode` (same as
`pkill -USR1 -x waysuspend`) — and bind it to a key:

```bash
# sway (~/.config/sway/config)
bindsym $mod+g exec waysuspend --toggle-game-mode
# Hyprland (hyprland.conf)
bind = SUPER, G, exec, waysuspend --toggle-game-mode
# niri (config.kdl, inside binds { })
Mod+G { spawn "waysuspend" "--toggle-game-mode"; }
```

On KDE Plasma, add it under System Settings → Keyboard → Shortcuts →
Add New → Command or Script.

Only apps with a rule are frozen. To freeze e.g. a chat client while you
play, give it a rule; don't give one to voice chat or music you want to
keep running during the game.

## Autostart

**systemd (recommended)** — restarted on failure, and
`ExecStopPost=waysuspend --resume-all` guarantees nothing stays frozen:

```bash
systemctl --user enable --now waysuspend.service
```

The service needs your session environment. Most desktops export it; on a
bare compositor add one line:

```bash
# sway (~/.config/sway/config)
exec dbus-update-activation-environment --systemd --all && systemctl --user start waysuspend
# Hyprland (hyprland.conf)
exec-once = dbus-update-activation-environment --systemd --all && systemctl --user start waysuspend
# niri (config.kdl)
spawn-at-startup "sh" "-c" "dbus-update-activation-environment --systemd --all && systemctl --user start waysuspend"
```

Or simply run `waysuspend` from your compositor's autostart. Only one
instance runs per session.

## Comparison with similar tools

| | **waysuspend** | [xsuspender](https://github.com/kernc/xsuspender) | [hyprfreeze](https://github.com/Zerodya/hyprfreeze) | [runwhenidle](https://github.com/perk11/runwhenidle) |
|---|---|---|---|---|
| Purpose | freeze unfocused apps | freeze unfocused apps | freeze a game / window on demand | run a job only while you're idle |
| Wayland | ✅ sway, KDE, Hyprland, niri, wlroots | ❌ crashes | Hyprland, sway | ✅ |
| X11 | ✅ | ✅ | ❌ | ✅ |
| Trigger | automatic, on focus loss | automatic, on focus loss | manual (hotkey) | user activity |
| Per-app rules | ✅ | ✅ | ❌ | ❌ |
| Battery-aware | ✅ UPower / sysfs | ✅ sysfs | ❌ | ❌ |
| Resumes apps if it crashes | ✅ | ❌ | — | — |
| Shows CPU% / GPU% per window | ✅ | ❌ | ❌ | ❌ |
| Game mode | ✅ freezes background apps while a game is focused | ❌ | ❌ (freezes the game itself) | ❌ |

## Benchmarks

Measured on headless sway, labwc, KWin and Xvfb; full report with method
and raw data in [bench/RESULTS.md](bench/RESULTS.md).

| | xsuspender 1.1 | **waysuspend** |
|---|---|---|
| Runs on Wayland | ❌ segfaults | ✅ |
| Busy unfocused app, CPU used in 10 s (sway / labwc / KWin) ¹ | 9.9 s (no effect) | **1.0 / 1.0 / 1.0 s** |
| Focused app's throughput with 8 busy background apps (4 cores) | — | **2.3×** |
| Daemon idle wake-ups per minute | 60 | **0** (UPower) / **6** (sysfs) |
| Daemon memory (RSS) | 67 MB | **4–5 MB** |
| Daemon CPU per focus change (X11 / sway) | 113 µs / — | **16 / 3 µs** |
| Suspend a 101-process browser-like tree | 602 ms, blocking | **5 ms** |
| Suspend timing accuracy (`suspend_delay = 1`) | 1249 ms ± 352 | **1004 ms ± 6** |

¹ Without any tool: 9.7–9.8 s. 1.0 s is the configured 1-second delay.

## FAQ

**How do I stop background apps from draining my laptop battery on Wayland?**
Install waysuspend, add a rule per heavy app (browser, Slack, Discord,
IDE) to `~/.config/waysuspend.conf`, and enable `waysuspend.service`.
Unfocused apps are frozen with `SIGSTOP` and resumed when you focus them.

**Is there an xsuspender alternative that works on Wayland?**
Yes — waysuspend. It reads xsuspender configuration files unchanged and
supports sway, KDE Plasma, Hyprland, niri and wlroots compositors in
addition to X11.

**Does it work on GNOME?**
Only for XWayland apps. GNOME's compositor (Mutter) doesn't expose the
focused window's process to other programs on Wayland.

**Will a frozen app lose data or crash?**
No. `SIGSTOP` pauses a process; `SIGCONT` resumes it exactly where it
stopped. Network connections may time out if an app is frozen for a long
time; use `resume_every` for apps that must stay connected.

**What if waysuspend crashes while apps are frozen?**
Every stopped process is recorded *before* it is stopped. The next run,
`waysuspend --resume-all`, or the systemd unit's `ExecStopPost` resumes it.
waysuspend also resumes everything if the compositor or X server exits.

**Does it reduce GPU usage too?**
Yes. A stopped process can't submit GPU work, so a frozen video or WebGL
page stops using the GPU. `waysuspend --list-windows` shows each window's
GPU% (amdgpu, i915, xe, … via DRM fdinfo).

**How do I get more FPS / free the GPU while gaming on Linux?**
Use [game mode](#game-mode): add `game_mode = true` to a rule for your
games (e.g. `match_app_id_contains = steam_app_`) and rules for the apps
that load your GPU in the background (browser, Discord, Slack, IDE).
While the game is focused they are frozen and use no GPU or CPU at all;
`game_power_profile = performance` also switches the power profile, and
it goes back even if waysuspend is killed. waysuspend doesn't make the GPU
itself faster: how much you gain depends on what was using it.

**Which apps should I not suspend?**
Music players, downloads, file sync, anything that must keep running in
the background. Messengers are fine with `resume_every`.

**Known limitations**
Clipboard pasting from a frozen app waits until it's resumed; frozen
windows may not redraw until focused; some desktops mark long-frozen
windows as "not responding" (use `resume_every`); apps minimized to the
system tray need `resume_every` to react to tray clicks.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). End-to-end tests run against real
headless sway, labwc, KWin and X11 sessions: `make integration`.

## Credits & license

waysuspend is inspired by [xsuspender](https://github.com/kernc/xsuspender)
by kernc, whose configuration format it keeps compatible.

Copyright © Yusif Ezizov / [Azedev](https://azedev.com). Licensed under the
[PolyForm Noncommercial License 1.0.0](LICENSE): free for personal,
educational, research and other noncommercial use, with the copyright notice
kept. Commercial use requires a separate license from the author:
[azedev.com](https://azedev.com).
