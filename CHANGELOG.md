# Changelog

## 1.1.0 — game mode

* Game mode: rules with `game_mode = true` mark games. While one is
  focused, every other app matching a rule is frozen at once — also on AC
  power and without `resume_every` wake-ups — so background browsers,
  video and Electron apps stop taking GPU and CPU time from the game.
  Leaving the game resumes them (or hands them back to their normal rule);
  switching between games thaws nothing.
* `game_power_profile = performance` switches power-profiles-daemon to the
  given profile while the game is focused and restores the previous one
  afterwards. `performance` and `power-saver` use the daemon's
  `HoldProfile`, which is released even if waysuspend is killed.
* Focus going briefly to no window doesn't end game mode: it waits 1.5 s
  for the game to get focus back, so nothing is thawed and refrozen.
* `waysuspend --toggle-game-mode` (or `SIGUSR1`) turns game mode on or off
  for the focused window, for games without a rule; bind it to a hotkey.
* `--list-windows` shows game rules as `Name (game)`.
* The program that started the game (Steam, Lutris, a terminal, …) is never
  frozen by game mode; apps opening windows meanwhile are, after 2 s.
* Example configuration: a `[Steam games]` preset (`steam_app_`).
* Fix: with UPower (or on KDE), the daemon woke up twice a second, from a
  thread zbus started to connect to D-Bus. waysuspend now connects the
  socket itself and is wake-up free again.

## 1.0.0 — first release

waysuspend freezes unfocused applications on Wayland and X11 to save
battery and CPU.

* Backends: sway (i3-ipc), Hyprland (IPC), niri (event stream),
  KDE Plasma / KWin 5.27 & 6 (KWin script over D-Bus), any compositor with
  `wlr-foreign-toplevel-management` (labwc, river, wayfire, …), and X11
  (EWMH via x11rb). Auto-detected; `--backend` forces one.
* Per-app rules in an INI file, compatible with xsuspender's format;
  portable, case-insensitive `match_app_id_contains`.
* Crash safety: every stopped process is recorded before it is stopped and
  resumed on any exit, panic, SIGKILL (next start or `--resume-all`) or
  compositor loss (exit status 3). pidfd-based signalling never hits a
  recycled PID; the compositor, init and the parent are never stopped.
* Battery awareness via UPower's OnBattery signal, else sysfs polling.
* Event-driven: no wake-ups when idle (with UPower), 4–5 MB RSS.
* Subtree suspension with a single /proc scan (5 ms for 101 processes).
* `--list-windows` with PID, CPU% and GPU% (DRM fdinfo) per window;
  `--dry-run`, `--verbose`, `--startup-timeout`, single-instance lock.
* systemd user unit, XDG autostart entry, man page.
* Tests: unit tests, end-to-end tests against headless sway, labwc, KWin,
  X11 and XWayland plus Hyprland/niri protocol mocks and a mock UPower;
  benchmarks against xsuspender 1.1 in `bench/`.
