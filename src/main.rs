//! waysuspend daemon / command line.

use waysuspend::{backend, config, core, power, proc, state, usage, EXIT_BACKEND_LOST};

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use backend::Event;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---- logging (GLib-style lines on stderr) ----

struct Logger {
    debug: bool,
}

impl log::Log for Logger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.level() <= log::Level::Info || self.debug
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            log::Level::Error => "CRITICAL",
            log::Level::Warn => "WARNING",
            log::Level::Info => "Message",
            _ => "DEBUG",
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs() % 86400;
        let _ = writeln!(
            std::io::stderr().lock(),
            "waysuspend-{level}: {:02}:{:02}:{:02}.{:03}: {}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60,
            now.subsec_millis(),
            record.args()
        );
    }

    fn flush(&self) {}
}

// ---- command line ----

#[derive(Default)]
struct Opts {
    backend: Option<String>,
    config: Option<PathBuf>,
    list_windows: bool,
    list_backends: bool,
    resume_all: bool,
    toggle_game_mode: bool,
    dry_run: bool,
    verbose: bool,
    startup_timeout: u64,
}

const HELP: &str = "\
Usage:
  waysuspend [OPTION…]

Automatically suspend inactive (unfocused) windows (processes)
on Wayland and X11 to save battery life.

Options:
  -b, --backend=NAME       Window-system backend: auto (default), sway, hyprland,
                           niri, kwin, wlr, x11
  -c, --config=FILE        Configuration file (default: ~/.config/waysuspend.conf)
  -l, --list-windows       Print windows (PID, app_id/WM_CLASS, title) and matching
                           rules, then exit
  --list-backends          Print compiled-in backends and whether they're detected
  --resume-all             Resume (SIGCONT) processes left stopped by a crashed
                           instance, then exit
  -g, --toggle-game-mode   Toggle game mode for the focused window in the running
                           instance (same as sending it SIGUSR1), then exit
  -n, --dry-run            Log what would be done without sending signals or
                           running scripts
  --startup-timeout=SEC    Keep retrying to connect to the compositor for this many
                           seconds (default 15)
  -v, --verbose            Print debug messages
  -V, --version            Print version and exit
  -h, --help               Show this help

Supported sessions: sway, Hyprland, niri, KDE Plasma (KWin), other
wlroots-based Wayland compositors (labwc, river, wayfire, ...), and X11.
Use --list-windows to find app_id / WM_CLASS values for matching rules.

Game mode: while a window matching a rule with `game_mode = true` (or one
made a game with --toggle-game-mode) is focused, every other managed app is
frozen at once, on AC too, without periodic wake-ups, so the game gets all
the CPU and GPU; `game_power_profile = performance` also switches the power
profile meanwhile. Bind --toggle-game-mode to a hotkey for any other app.

To debug new configuration before it is put into use (recommended):

    waysuspend --verbose --dry-run

To run it as a service, use the provided systemd user unit:

    systemctl --user enable --now waysuspend.service

Read waysuspend(1) manual for more information.
";

fn parse_args() -> Result<Opts, String> {
    let mut o = Opts {
        startup_timeout: 15,
        ..Default::default()
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("Missing argument for {name}"))
        };
        match flag.as_str() {
            "-b" | "--backend" => o.backend = Some(value(&flag)?),
            "-c" | "--config" => o.config = Some(PathBuf::from(value(&flag)?)),
            "-l" | "--list-windows" => o.list_windows = true,
            "--list-backends" => o.list_backends = true,
            "--resume-all" => o.resume_all = true,
            "-g" | "--toggle-game-mode" => o.toggle_game_mode = true,
            "-n" | "--dry-run" => o.dry_run = true,
            "-v" | "--verbose" => o.verbose = true,
            "--startup-timeout" => {
                o.startup_timeout = value(&flag)?
                    .parse()
                    .map_err(|_| "Invalid --startup-timeout")?
            }
            "-V" | "--version" => {
                println!("waysuspend {VERSION}");
                std::process::exit(0);
            }
            "-h" | "--help" | "-?" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            _ => return Err(format!("Unknown option {arg}")),
        }
    }
    Ok(o)
}

fn print_windows(d: &core::Daemon, backend: &str) {
    println!("Backend: {backend}");
    println!(
        "{:<3} {:<14} {:<8} {:>6} {:>6} {:<28} {:<24} {:<20} TITLE",
        "", "ID", "PID", "CPU%", "GPU%", "APP_ID", "WM_CLASS (instance/class)", "RULE"
    );
    let mut windows: Vec<_> = d.registry.iter().collect();
    windows.sort_by_key(|w| w.id);
    // CPU/GPU usage of each window's process and its descendants, sampled
    // once over a short interval (only here; the daemon never polls this)
    let families: Vec<Vec<i32>> = windows
        .iter()
        .map(|w| usage::process_family(w.pid))
        .collect();
    let usages = usage::measure(&families, std::time::Duration::from_millis(400));
    for (w, u) in windows.into_iter().zip(usages) {
        let cpu = if w.pid != 0 {
            format!("{:.1}", u.cpu)
        } else {
            "-".into()
        };
        let gpu = u.gpu.map_or("n/a".to_owned(), |g| format!("{g:.1}"));
        let rule = d.rule_of(w).map_or("-".to_owned(), |r| {
            let r = &d.rules.0[r];
            if r.game_mode {
                format!("{} (game)", r.name)
            } else {
                r.name.clone()
            }
        });
        let pid = if w.pid != 0 {
            format!("{}{}", w.pid, if w.pid_guessed { "?" } else { "" })
        } else {
            "-".into()
        };
        let cls = format!(
            "{}/{}",
            w.wm_class.as_deref().unwrap_or(""),
            w.wm_class_group.as_deref().unwrap_or("")
        );
        println!(
            "{:<3} {:<14x} {:<8} {:>6} {:>6} {:<28} {:<24} {:<20} {}",
            if w.id == d.registry.active_id() {
                "*"
            } else {
                ""
            },
            w.id,
            pid,
            cpu,
            gpu,
            w.app_id.as_deref().unwrap_or(""),
            cls,
            rule,
            w.title.as_deref().unwrap_or("")
        );
    }
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n\n{HELP}");
            std::process::exit(1);
        }
    };
    let debug_env = std::env::var("G_MESSAGES_DEBUG")
        .is_ok_and(|v| v.contains("waysuspend") || v.contains("all"));
    log::set_boxed_logger(Box::new(Logger {
        debug: opts.verbose || debug_env,
    }))
    .unwrap();
    log::set_max_level(log::LevelFilter::Debug);

    if opts.list_backends {
        for b in backend::all() {
            println!(
                "{:<10} {:<10} {}",
                b.name,
                if (b.detect)() { "detected" } else { "-" },
                b.description
            );
        }
        return;
    }
    proc::DRY_RUN.store(opts.dry_run, std::sync::atomic::Ordering::Relaxed);
    if opts.resume_all {
        println!("Resumed {} process(es).", state::recover());
        return;
    }
    if opts.toggle_game_mode {
        std::process::exit(toggle_game_mode());
    }
    std::process::exit(run(opts));
}

/// Ask the running instance to toggle game mode for the focused window.
fn toggle_game_mode() -> i32 {
    let Some(pid) = state::running_pid() else {
        eprintln!("No waysuspend instance is running for this session.");
        return 1;
    };
    if unsafe { libc::kill(pid, libc::SIGUSR1) } != 0 {
        eprintln!(
            "Cannot signal waysuspend (PID {pid}): {}",
            std::io::Error::last_os_error()
        );
        return 1;
    }
    println!("Toggled game mode for the focused window (waysuspend PID {pid}).");
    0
}

fn run(opts: Opts) -> i32 {
    let path = opts.config.clone().unwrap_or_else(config::default_path);
    let rules = match config::load(&path) {
        Ok(r) => r,
        Err(errors) => {
            for e in &errors {
                log::warn!("{e}");
            }
            log::warn!(
                "Errors encountered while parsing config '{}'.",
                path.display()
            );
            if !opts.list_windows {
                return 1;
            }
            config::Rules(Vec::new())
        }
    };

    if !opts.list_windows {
        if !state::lock() {
            eprintln!("Another waysuspend instance is already running for this session.");
            return 1;
        }
        // Resume anything a crashed previous instance left stopped
        state::recover();
        // Never leave processes frozen, however we go down
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            prev(info);
            state::emergency_resume();
        }));
    }

    // SIGUSR1 toggles game mode. Registered now, so that a
    // --toggle-game-mode sent while we wait for the compositor doesn't kill
    // us (its default action); handled once running.
    let signals = (!opts.list_windows)
        .then(|| signal_hook::iterator::Signals::new([libc::SIGUSR1]).ok())
        .flatten();

    let (tx, rx) = mpsc::channel::<Event>();

    // At session start we may run before the compositor (or KWin's D-Bus
    // interface) is ready; keep retrying for a while.
    let deadline = Instant::now() + Duration::from_secs(opts.startup_timeout);
    let (info, mut backend) = loop {
        match backend::start(opts.backend.as_deref(), &tx, opts.list_windows) {
            Ok(b) => break b,
            Err(e) if opts.list_windows || Instant::now() >= deadline => {
                eprintln!("waysuspend: {e}");
                state::shutdown();
                return 1;
            }
            Err(e) => {
                log::debug!("No backend yet ({e}); retrying ...");
                // Drop anything a half-started backend may have reported
                while rx.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    };

    let mut d = core::Daemon::new(rules, info.name);
    while let Ok(ev) = rx.try_recv() {
        d.handle(ev);
    }
    log::info!(
        "Using backend '{}' ({}); {} window(s)",
        info.name,
        info.description,
        d.registry.len()
    );

    if opts.list_windows {
        // Give asynchronous backends (kwin) a moment to report state
        let end = Instant::now() + Duration::from_millis(300);
        while let Ok(ev) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            d.handle(ev);
        }
        print_windows(&d, info.name);
        backend.stop();
        return 0;
    }

    // Graceful exit (resuming everything) on SIGINT/TERM/HUP
    if let Some(mut signals) = signals {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let _ = signals.add_signal(sig);
        }
        let tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                for sig in signals.forever() {
                    let _ = tx.send(if sig == libc::SIGUSR1 {
                        Event::GameToggle
                    } else {
                        Event::Signal(sig)
                    });
                }
            });
    }
    power::start(&tx);
    drop(tx);

    let code = loop {
        let timeout = d
            .next_deadline()
            .map(|t| t.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(3600));
        match rx.recv_timeout(timeout) {
            Ok(ev) => {
                if let core::Flow::Exit(code) = d.handle(ev) {
                    break code;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break EXIT_BACKEND_LOST,
        }
        d.tick();
    };

    log::debug!("Exiting ...");
    d.shutdown();
    backend.stop();
    // Anything still recorded as stopped (shouldn't be) gets resumed
    state::flush();
    state::recover();
    state::shutdown();
    log::debug!("Bye.");
    code
}
