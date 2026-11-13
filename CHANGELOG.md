# Changelog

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
