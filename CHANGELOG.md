# Changelog

## Unreleased

Fixes:

* An application is no longer suspended while one of its windows is focused.
  Moving between two windows of a process of which only one matches a rule
  (e.g. `match_wm_name_contains`) used to freeze it. (Downclocking still
  applies to the focused window, as documented.)
* Closing the focused window of an application that has other windows, then
  focusing something else, now suspends it.
* `suspend_subtree_pattern`: an application launched from a suspended
  terminal keeps running while focused; jobs stopped with Ctrl-Z are no
  longer resumed along with the terminal; processes whose parent exited
  while they were stopped are no longer left frozen.
* `exec_suspend` / `exec_resume` run in the background. A slow script used to
  delay resuming every other application, for up to 20 seconds.
  `exec_resume` now always follows a successful `exec_suspend`.
* Switching to AC power also resumes `only_on_battery` processes whose window
  is gone (e.g. minimized to the system tray).
* A recycled PID is no longer mistaken for an already suspended process.
* `--resume-all` no longer deletes the crash-recovery record of a running
  instance; a failed write of that record is retried.
* The terminal waysuspend was started from is never stopped: its blocked
  output could stall waysuspend itself.
* X11: windows of remote clients (`ssh -X`) are left alone. Their PID was
  taken for that of an unrelated local process.
* KWin: window events are handled strictly in order.
* Hyprland: title changes no longer query the full window list.

New:

* `SIGHUP` (`systemctl --user reload waysuspend`) reloads the configuration;
  a file with errors is rejected and the current rules are kept.
* `--check-config` validates the configuration file.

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
