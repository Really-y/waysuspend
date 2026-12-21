//! Backend-agnostic core: which processes to stop and resume, and when.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::backend::Event;
use crate::config::Rules;
use crate::exec::{self, ScriptEnv};
use crate::proc::{self, Proc};
use crate::profile;
use crate::state;
use crate::window::{Registry, Window, WindowId};

const DOWNCLOCK_SLICE: Duration = Duration::from_millis(100);
const DOWNCLOCK_UPDATE: Duration = Duration::from_secs(10);
/// How long focus may be on nothing (alt-tab, workspace switch, a game
/// recreating its fullscreen surface) before game mode ends.
const GAME_GRACE: Duration = Duration::from_millis(1500);
/// How long a window that shows up during game mode may take to get focus
/// before it is frozen like the others.
const GAME_NEW_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Will be stopped at this instant.
    Queued(Instant),
    /// Stopped; periodically woken at this instant (resume_every), if any.
    Suspended(Option<Instant>),
}

/// A window/process tracked as queued for suspension or suspended.
#[derive(Debug)]
struct Entry {
    rule: usize,
    wm_name: String,
    app_id: String,
    wid: WindowId,
    pid: i32,
    proc: Proc,
    phase: Phase,
    /// Frozen (or kept frozen without wake-ups) by game mode.
    game_held: bool,
}

struct Downclocked {
    rule: usize,
    wid: WindowId,
    pid: i32,
    proc: Proc,
    /// Stopped until this slice counter value; None while running.
    sleep_until: Option<u32>,
}

pub struct Daemon {
    pub registry: Registry,
    pub rules: Rules,
    pub on_battery: bool,
    pub backend_name: &'static str,
    entries: HashMap<u64, Entry>,
    next_entry: u64,
    downclocked: Vec<Downclocked>,
    slice_counter: u32,
    next_slice: Option<Instant>,
    next_downclock_update: Option<Instant>,
    /// Game mode: the focused game's main window and its PID, while active.
    game: Option<(WindowId, i32)>,
    /// Window made a game by the manual toggle (SIGUSR1).
    game_pin: Option<WindowId>,
    /// Game (by rule) for which game mode was toggled off manually.
    game_suppressed: Option<WindowId>,
    /// Applies and reverts games' `game_power_profile`.
    profile: profile::Switcher,
    /// Focus left the game for no window: leave game mode at this instant
    /// unless the game is focused again first.
    game_leave_at: Option<Instant>,
}

/// What the main loop should do after an event.
pub enum Flow {
    Continue,
    Exit(i32),
}

impl Daemon {
    pub fn new(rules: Rules, backend_name: &'static str) -> Self {
        Daemon {
            registry: Registry::default(),
            rules,
            on_battery: false,
            backend_name,
            entries: HashMap::new(),
            next_entry: 0,
            downclocked: Vec::new(),
            slice_counter: 0,
            next_slice: None,
            next_downclock_update: None,
            game: None,
            game_pin: None,
            game_suppressed: None,
            profile: profile::Switcher::default(),
            game_leave_at: None,
        }
    }

    /// Is game mode active?
    pub fn game_mode(&self) -> bool {
        self.game.is_some()
    }

    pub fn rule_of(&self, w: &Window) -> Option<usize> {
        self.rules.for_window(w)
    }

    pub fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Upsert(w) => {
                let id = w.id;
                let key = |d: &Self, w: &Window| (d.rule_of(w), w.pid);
                let new = Some(key(self, &w));
                let old = self.registry.get(id).map(|w| key(self, w));
                self.registry.put(w);
                // app_id / title may decide whether the focused window is a game
                self.update_game();
                if old != new {
                    self.freeze_late_window(id);
                }
            }
            Event::Title(id, title) => {
                if let Some(w) = self.registry.get(id).cloned() {
                    self.registry.put(Window {
                        title: Some(title),
                        ..w
                    });
                    self.update_game();
                }
            }
            Event::Remove(id) => {
                // Entries keyed by PID may outlive their window (minimized to
                // tray); liveness is checked via pidfd when they're due.
                self.registry.remove(id);
                if self.game_pin == Some(id) {
                    self.game_pin = None;
                }
                if self.game_suppressed == Some(id) {
                    self.game_suppressed = None;
                }
                if self.game.is_some_and(|(g, _)| g == id) {
                    log::debug!("Game window {id:#x} closed");
                    self.leave_game();
                }
            }
            Event::Active(id) => self.set_active(id),
            Event::GameToggle => self.toggle_game(),
            Event::Power(on_battery) => self.power_changed(on_battery),
            Event::Lost(backend, reason) => {
                log::warn!(
                    "Backend '{backend}' lost: {reason}. Resuming all processes and exiting."
                );
                return Flow::Exit(crate::EXIT_BACKEND_LOST);
            }
            Event::Signal(sig) => {
                log::debug!("Caught signal {sig}");
                return Flow::Exit(0);
            }
        }
        Flow::Continue
    }

    fn same_process(&self, a: Option<&Window>, b: Option<&Window>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) if a.id == b.id => true,
            (Some(a), Some(b)) => {
                a.pid != 0
                    && a.pid == b.pid
                    && self
                        .rule_of(a)
                        .is_some_and(|r| self.rules.0[r].send_signals && self.rule_of(b) == Some(r))
            }
            _ => false,
        }
    }

    pub fn set_active(&mut self, id: WindowId) {
        let prev = self.registry.set_active(id);
        if prev == id {
            return;
        }
        let active = self.registry.main_window(id).cloned();
        let mut prev = self.registry.main_window(prev).cloned();
        log::debug!(
            "Focus: {:#x} ({}) {} -> {:#x} ({}) {}",
            prev.as_ref().map_or(0, |w| w.id),
            prev.as_ref().map_or(0, |w| w.pid),
            prev.as_ref().and_then(|w| w.title.as_deref()).unwrap_or(""),
            active.as_ref().map_or(0, |w| w.id),
            active.as_ref().map_or(0, |w| w.pid),
            active
                .as_ref()
                .and_then(|w| w.title.as_deref())
                .unwrap_or("")
        );
        let game = active.as_ref().filter(|w| self.is_game(w)).cloned();
        if self.game.is_some() && active.is_none() {
            // Focus on nothing (or an unknown / non-main window) may be
            // transient: keep everything frozen for a moment, and defer the
            // game's own focus-loss handling too.
            if self.game_leave_at.is_none() {
                log::debug!("Game lost focus to no window; leaving game mode in {GAME_GRACE:?}");
                self.game_leave_at = Some(Instant::now() + GAME_GRACE);
            }
            return;
        }
        if self.game_leave_at.take().is_some() && prev.is_none() {
            // Focus went game -> nothing -> here: the game is the one that lost it
            prev = self
                .game
                .and_then(|(g, _)| self.registry.main_window(g).cloned());
        }
        if self.game.is_some() && game.is_none() {
            // The app the user is looking at comes back first
            if let Some(w) = &active {
                self.resume_window(w);
            }
            self.leave_game();
        }
        if !self.same_process(active.as_ref(), prev.as_ref()) {
            if let Some(w) = &active {
                self.resume_window(w);
            }
            if let Some(w) = &prev {
                self.suspend_window(w);
            }
        }
        if let Some(g) = &game {
            self.enter_game(g);
        }
    }

    // ---- game mode: freeze everything else while a game is focused ----

    pub fn is_game(&self, w: &Window) -> bool {
        self.game_pin == Some(w.id)
            || (self.game_suppressed != Some(w.id)
                && self.rule_of(w).is_some_and(|r| self.rules.0[r].game_mode))
    }

    /// Bring game mode in line with the focused window, after a change other
    /// than focus (window properties, toggle, window closed).
    fn update_game(&mut self) {
        let active = self
            .registry
            .main_window(self.registry.active_id())
            .cloned();
        let desired = active.clone().filter(|w| self.is_game(w));
        if self.game_leave_at.is_some() {
            if active.is_none() {
                return; // Still focused on nothing: let the grace period run
            }
            // The focused window became known (focus reported before the window)
            self.game_leave_at = None;
            if desired.is_none() {
                self.finish_leaving_game();
                return;
            }
        }
        match (self.game, desired) {
            (Some(g), Some(w)) if g == (w.id, w.pid) => {}
            (Some(_), None) => self.leave_game(),
            (_, Some(w)) => self.enter_game(&w),
            (None, None) => {}
        }
    }

    /// Manual toggle (SIGUSR1 / --toggle-game-mode) for the focused window.
    fn toggle_game(&mut self) {
        if let Some((g, _)) = self.game {
            if self.game_pin == Some(g) {
                self.game_pin = None;
            }
            if self
                .registry
                .main_window(g)
                .is_some_and(|w| self.is_game(w))
            {
                self.game_suppressed = Some(g);
            }
            log::info!("Game mode toggled off");
            if self.game_leave_at.take().is_some() {
                self.finish_leaving_game();
                return;
            }
        } else {
            let Some(w) = self
                .registry
                .main_window(self.registry.active_id())
                .cloned()
            else {
                log::info!("Game mode: no focused window to make a game");
                return;
            };
            if self.game_suppressed == Some(w.id) {
                self.game_suppressed = None;
            } else {
                self.game_pin = Some(w.id);
            }
        }
        self.update_game();
    }

    /// `g` is the focused game: freeze every other managed app now, without
    /// periodic wake-ups, whatever the power source.
    fn enter_game(&mut self, g: &Window) {
        if self.game.replace((g.id, g.pid)) == Some((g.id, g.pid)) {
            return;
        }
        let now = Instant::now();

        // Never downclock the game itself
        self.downclocked.retain(|d| {
            if g.pid == 0 || d.pid != g.pid {
                return true;
            }
            if d.sleep_until.is_some() {
                d.proc.signal(libc::SIGCONT);
            }
            false
        });

        let windows: Vec<Window> = self
            .registry
            .iter()
            .filter(|w| self.registry.main_window(w.id).map(|m| m.id) == Some(w.id))
            .cloned()
            .collect();
        for w in &windows {
            self.freeze_for_game(w, now);
        }

        // The game itself and its launcher must run, whatever queued or
        // stopped them (another window of theirs, unplugging AC, ...)
        let spared: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.wid == g.id || self.game_needs(e))
            .map(|(&k, _)| k)
            .collect();
        for k in spared {
            if matches!(self.entries[&k].phase, Phase::Queued(_)) {
                self.entries.remove(&k);
            } else {
                self.continue_entry(k);
            }
        }

        // Hold everything (including apps whose window is gone, e.g. in the
        // tray): due now, no periodic wake-ups.
        let held = self.entries.len();
        for e in self.entries.values_mut() {
            e.phase = match e.phase {
                Phase::Queued(_) => Phase::Queued(now),
                Phase::Suspended(_) => Phase::Suspended(None),
            };
            e.game_held = true;
        }

        let rule = self.rule_of(g);
        log::info!(
            "Game mode on{}: {} — freezing {held} app(s)",
            rule.map_or(String::new(), |r| format!(" [{}]", self.rules.0[r].name)),
            g.title.as_deref().unwrap_or("")
        );
        let wanted = rule.and_then(|r| self.rules.0[r].game_power_profile.as_deref());
        self.profile.request(wanted);
    }

    /// Would stopping this entry hurt the focused game? True for the game's
    /// own process and its relatives: a stopped launcher (Steam, Lutris, a
    /// terminal) blocks the game on its output pipe, and the launcher's
    /// `suspend_subtree_pattern` may include the game itself.
    fn game_needs(&self, e: &Entry) -> bool {
        self.rules.0[e.rule].send_signals
            && self.game.is_some_and(|(_, pid)| proc::related(e.pid, pid))
    }

    /// Queue a window for being frozen by game mode at `at`, if it has a rule
    /// and isn't queued or suspended already.
    fn freeze_for_game(&mut self, w: &Window, at: Instant) {
        let Some(rule) = self.rule_of(w) else { return };
        if self.game.is_some_and(|(g, _)| g == w.id)
            || (self.rules.0[rule].send_signals && w.pid <= 0)
            || self.find_entry(w, rule, true).is_some()
            || self.find_entry(w, rule, false).is_some()
        {
            return;
        }
        log::debug!(
            "Game mode: suspending {:#x} ({}): {}",
            w.id,
            w.pid,
            w.title.as_deref().unwrap_or("")
        );
        self.enqueue(w, rule, at);
    }

    /// A window appeared (or became identifiable) during game mode: opened in
    /// the background, or reported after the game when we start mid-game.
    /// It's probably about to be focused, so leave it a moment.
    fn freeze_late_window(&mut self, id: WindowId) {
        if self.game.is_none() {
            return;
        }
        if let Some(w) = self.registry.main_window(id).filter(|w| w.id == id) {
            self.freeze_for_game(&w.clone(), Instant::now() + GAME_NEW_WINDOW);
        }
    }

    /// Leave game mode after focus went to nothing, then handle the game's
    /// focus loss that was deferred (it's suspended per its own rule).
    fn finish_leaving_game(&mut self) {
        let old = self
            .game
            .and_then(|(g, _)| self.registry.main_window(g).cloned());
        let active = self
            .registry
            .main_window(self.registry.active_id())
            .cloned();
        if let Some(a) = &active {
            self.resume_window(a);
        }
        self.leave_game();
        if let Some(w) = old {
            if active
                .as_ref()
                .is_some_and(|a| self.same_process(Some(a), Some(&w)))
            {
                return;
            }
            self.suspend_window(&w);
        }
    }

    /// The game lost focus or closed: give held apps their normal treatment
    /// back (resumed, unless their rule would keep them suspended).
    fn leave_game(&mut self) {
        self.game_leave_at = None;
        if self.game.take().is_none() {
            return;
        }
        let now = Instant::now();
        let held: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.game_held)
            .map(|(&k, _)| k)
            .collect();
        let mut resumed = 0;
        for k in held {
            let e = &self.entries[&k];
            let r = &self.rules.0[e.rule];
            if self.on_battery || !r.only_on_battery {
                let (delay, every) = (r.delay, r.resume_every);
                let e = self.entries.get_mut(&k).unwrap();
                e.game_held = false;
                e.phase = match e.phase {
                    Phase::Queued(_) => Phase::Queued(now + Duration::from_secs(delay as u64)),
                    Phase::Suspended(_) => Phase::Suspended(
                        (every > 0).then(|| now + Duration::from_secs(every as u64)),
                    ),
                };
            } else if matches!(e.phase, Phase::Queued(_)) {
                self.entries.remove(&k);
            } else {
                self.continue_entry(k);
                resumed += 1;
            }
        }
        log::info!("Game mode off: resumed {resumed} app(s)");
        self.profile.request(None);
    }

    fn find_entry(&self, w: &Window, rule: usize, queued: bool) -> Option<u64> {
        let by_pid = self.rules.0[rule].send_signals;
        self.entries.iter().find_map(|(&k, e)| {
            let phase_ok = matches!(e.phase, Phase::Queued(_)) == queued;
            let key_ok = if by_pid {
                e.pid == w.pid
            } else {
                e.wid == w.id
            };
            (phase_ok && key_ok).then_some(k)
        })
    }

    fn resume_window(&mut self, w: &Window) {
        let Some(rule) = self.rule_of(w) else { return };
        if let Some(k) = self.find_entry(w, rule, true) {
            log::debug!(
                "Removing window {:#x} ({}) from suspension queue: {}",
                w.id,
                w.pid,
                w.title.as_deref().unwrap_or("")
            );
            self.entries.remove(&k);
        } else if let Some(k) = self.find_entry(w, rule, false) {
            log::debug!(
                "Resuming window {:#x} ({}): {}",
                w.id,
                w.pid,
                w.title.as_deref().unwrap_or("")
            );
            self.continue_entry(k);
        }
    }

    fn enqueue(&mut self, w: &Window, rule: usize, at: Instant) {
        let entry = Entry {
            rule,
            wm_name: w.title.clone().unwrap_or_default(),
            app_id: w.app_id.clone().unwrap_or_default(),
            wid: w.id,
            pid: w.pid,
            proc: Proc::new(w.pid),
            phase: Phase::Queued(at),
            game_held: self.game.is_some(),
        };
        self.next_entry += 1;
        self.entries.insert(self.next_entry, entry);
    }

    fn suspend_window(&mut self, w: &Window) {
        let Some(rule) = self.rule_of(w) else { return };
        let r = &self.rules.0[rule];
        if !self.on_battery && r.only_on_battery {
            return;
        }
        if r.send_signals && w.pid <= 0 {
            log::debug!(
                "Window {:#x} ({}) has no known PID; not suspending",
                w.id,
                w.title.as_deref().unwrap_or("")
            );
            return;
        }
        if self.find_entry(w, rule, true).is_some() || self.find_entry(w, rule, false).is_some() {
            return;
        }
        log::debug!(
            "Suspending window in {}s: {:#x} ({}): {}",
            r.delay,
            w.id,
            w.pid,
            w.title.as_deref().unwrap_or("")
        );
        let at = Instant::now() + Duration::from_secs(r.delay as u64);
        self.enqueue(w, rule, at);
    }

    fn script_env<'a>(&'a self, e: &'a Entry) -> ScriptEnv<'a> {
        ScriptEnv {
            pid: e.pid,
            window_id: e.wid,
            wm_name: &e.wm_name,
            app_id: &e.app_id,
            backend: self.backend_name,
        }
    }

    /// Queued entry is due: run exec_suspend and SIGSTOP.
    fn stop_entry(&mut self, k: u64) {
        let e = &self.entries[&k];
        let r = &self.rules.0[e.rule];
        if self.game_needs(e) {
            log::debug!("Not stopping {}: the focused game depends on it", e.pid);
            self.entries.remove(&k);
            return;
        }
        if let Some(script) = &r.exec_suspend {
            if exec::run(script, &self.script_env(e)) != 0 {
                log::debug!("Subprocess failed; not stopping the process.");
                self.entries.remove(&k);
                return;
            }
        }
        if r.send_signals {
            // Stopping is safe even if the window is gone (e.g. minimized to
            // tray): the pidfd guarantees we only ever signal the same process.
            if !e.proc.alive() {
                log::debug!("Process {} is gone; nothing to stop", e.pid);
                self.entries.remove(&k);
                return;
            }
            log::debug!("kill -STOP {}", e.pid);
            if !e.proc.signal(libc::SIGSTOP) {
                self.entries.remove(&k);
                return;
            }
            proc::signal_subtree(e.pid, libc::SIGSTOP, r.subtree_regex.as_ref());
        }
        // No periodic wake-ups while a game is focused
        let in_game = self.game.is_some();
        let wake = (r.resume_every > 0 && !in_game)
            .then(|| Instant::now() + Duration::from_secs(r.resume_every as u64));
        let e = self.entries.get_mut(&k).unwrap();
        e.phase = Phase::Suspended(wake);
        e.game_held |= in_game;
    }

    /// Run exec_resume and SIGCONT (subtree first, cf. Firefox); drops the entry.
    fn continue_entry(&mut self, k: u64) {
        let Some(e) = self.entries.get(&k) else {
            return;
        };
        let r = &self.rules.0[e.rule];
        if let Some(script) = &r.exec_resume {
            if exec::run(script, &self.script_env(e)) != 0 {
                log::debug!("Subprocess failed; resuming the process anyway.");
            }
        }
        log::debug!("kill -CONT {}", e.pid);
        if r.send_signals {
            proc::signal_subtree(e.pid, libc::SIGCONT, r.subtree_regex.as_ref());
            e.proc.signal(libc::SIGCONT);
        }
        self.entries.remove(&k);
    }

    fn entry_window_alive(&self, wid: WindowId, pid: i32, p: &Proc) -> bool {
        self.registry.get(wid).is_some_and(|w| w.pid == pid) && p.alive()
    }

    /// Periodic wake-up (resume_every): continue for resume_for seconds.
    fn wake_entry(&mut self, k: u64) {
        let e = &self.entries[&k];
        let r = &self.rules.0[e.rule];
        log::debug!(
            "Periodic awaking {:#x} ({}) for {} seconds",
            e.wid,
            e.pid,
            r.resume_for
        );
        if self.entry_window_alive(e.wid, e.pid, &e.proc) {
            let copy = Entry {
                rule: e.rule,
                wm_name: e.wm_name.clone(),
                app_id: e.app_id.clone(),
                wid: e.wid,
                pid: e.pid,
                proc: e.proc.clone(),
                phase: Phase::Queued(Instant::now() + Duration::from_secs(r.resume_for as u64)),
                game_held: false,
            };
            self.next_entry += 1;
            self.entries.insert(self.next_entry, copy);
        }
        self.continue_entry(k);
    }

    fn power_changed(&mut self, on_battery: bool) {
        if on_battery == self.on_battery {
            return;
        }
        self.on_battery = on_battery;
        log::debug!(
            "AC power = {}; State changed. Suspending/resuming windows.",
            !on_battery as i32
        );

        let active = self
            .registry
            .main_window(self.registry.active_id())
            // Focus is briefly on nothing: the game still counts as focused
            .or_else(|| self.registry.main_window(self.game?.0))
            .cloned();
        let windows: Vec<Window> = self.registry.iter().cloned().collect();
        for w in &windows {
            if self.registry.main_window(w.id).map(|m| m.id) != Some(w.id) || w.pid == 0 {
                continue;
            }
            let Some(rule) = self.rule_of(w) else {
                continue;
            };
            if active.is_some() && self.same_process(Some(w), active.as_ref()) {
                continue;
            }
            let r = &self.rules.0[rule];
            if on_battery && r.auto_on_battery {
                if self.find_entry(w, rule, true).is_none()
                    && self.find_entry(w, rule, false).is_none()
                {
                    let at = Instant::now() + Duration::from_secs(r.resume_for as u64);
                    self.enqueue(w, rule, at);
                }
            } else if !on_battery && r.only_on_battery && self.game.is_none() {
                // On AC, don't auto-resume windows that want to be suspended
                // also when on AC, e.g. VirtualBox
                self.resume_window(w);
            }
        }

        if self.rules.any_downclocks() {
            if on_battery {
                self.next_slice = Some(Instant::now() + DOWNCLOCK_SLICE);
                self.update_downclocked();
            } else {
                self.stop_downclocking();
            }
        }
    }

    // ---- downclocking: alternate STOP/CONT in 100 ms slices ----

    fn update_downclocked(&mut self) {
        self.next_downclock_update = Some(Instant::now() + DOWNCLOCK_UPDATE);
        let windows: Vec<Window> = self.registry.iter().cloned().collect();
        for w in windows {
            if self.registry.main_window(w.id).map(|m| m.id) != Some(w.id) || w.pid == 0 {
                continue;
            }
            let Some(rule) = self.rule_of(&w) else {
                continue;
            };
            if self.rules.0[rule].downclock_on_battery == 0
                || self.downclocked.iter().any(|d| d.pid == w.pid)
                || self.game.is_some_and(|(_, pid)| pid == w.pid)
            {
                continue;
            }
            log::debug!(
                "Downclocking {:#x} ({}): {}",
                w.id,
                w.pid,
                w.title.as_deref().unwrap_or("")
            );
            self.downclocked.push(Downclocked {
                rule,
                wid: w.id,
                pid: w.pid,
                proc: Proc::new(w.pid),
                sleep_until: None,
            });
        }
    }

    fn downclock_slice(&mut self) {
        self.slice_counter = self.slice_counter.wrapping_add(1);
        let counter = self.slice_counter;
        let mut list = std::mem::take(&mut self.downclocked);
        list.retain_mut(|d| {
            let alive = self.registry.get(d.wid).is_some_and(|w| w.pid == d.pid) && d.proc.alive();
            match d.sleep_until {
                None => {
                    if !alive {
                        return false;
                    }
                    d.proc.signal(libc::SIGSTOP);
                    d.sleep_until =
                        Some(counter + self.rules.0[d.rule].downclock_on_battery as u32);
                    true
                }
                Some(until) if counter >= until => {
                    // Don't resume what the main mechanism has fully suspended
                    let fully = self.entries.values().any(|e| {
                        e.pid == d.pid
                            && matches!(e.phase, Phase::Suspended(_))
                            && self.rules.0[e.rule].send_signals
                    });
                    if !fully {
                        d.proc.signal(libc::SIGCONT);
                    }
                    d.sleep_until = None;
                    alive
                }
                Some(_) => true,
            }
        });
        self.downclocked = list;
    }

    fn stop_downclocking(&mut self) {
        for d in self.downclocked.drain(..) {
            if d.sleep_until.is_some() {
                log::debug!("Normal-clocking {:#x} ({})", d.wid, d.pid);
                d.proc.signal(libc::SIGCONT);
            }
        }
        self.next_slice = None;
        self.next_downclock_update = None;
    }

    // ---- timers ----

    pub fn next_deadline(&self) -> Option<Instant> {
        let entries = self.entries.values().filter_map(|e| match e.phase {
            Phase::Queued(t) => Some(t),
            Phase::Suspended(t) => t,
        });
        entries
            .chain(self.next_slice)
            .chain(self.next_downclock_update)
            .chain(self.game_leave_at)
            .chain(state::flush_deadline())
            .min()
    }

    /// Run everything that is due.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let due: Vec<(u64, Phase)> = self
            .entries
            .iter()
            .filter(|(_, e)| match e.phase {
                Phase::Queued(t) => t <= now,
                Phase::Suspended(Some(t)) => t <= now,
                Phase::Suspended(None) => false,
            })
            .map(|(&k, e)| (k, e.phase))
            .collect();
        for (k, phase) in due {
            match phase {
                Phase::Queued(_) => self.stop_entry(k),
                Phase::Suspended(_) => self.wake_entry(k),
            }
        }
        if self.on_battery && self.next_slice.is_some_and(|t| t <= now) {
            self.next_slice = Some(now + DOWNCLOCK_SLICE);
            self.downclock_slice();
        }
        if self.on_battery && self.next_downclock_update.is_some_and(|t| t <= now) {
            self.update_downclocked();
        }
        if self.game_leave_at.is_some_and(|t| t <= now) {
            self.game_leave_at = None;
            log::debug!("No window focused for {GAME_GRACE:?}");
            self.finish_leaving_game();
        }
        state::flush_if_due();
    }

    /// Resume everything we stopped.
    pub fn shutdown(&mut self) {
        let suspended: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| matches!(e.phase, Phase::Suspended(_)))
            .map(|(&k, _)| k)
            .collect();
        for k in suspended {
            self.continue_entry(k);
        }
        self.entries.clear();
        self.stop_downclocking();
        self.game = None;
        self.profile.finish();
    }

    #[cfg(test)]
    fn counts(&self) -> (usize, usize) {
        let queued = self
            .entries
            .values()
            .filter(|e| matches!(e.phase, Phase::Queued(_)))
            .count();
        (queued, self.entries.len() - queued)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_str;
    use crate::proc::tests::{reap, spawn};

    fn run_for(d: &mut Daemon, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            d.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn st(pid: i32) -> Option<char> {
        proc::state(pid)
    }

    fn daemon(conf: &str) -> Daemon {
        let (rules, errs) = parse_str(conf);
        assert!(errs.is_empty(), "{errs:?}");
        Daemon::new(rules, "test")
    }

    #[test]
    fn focus_flow() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 2\nresume_for = 1\n\
                            only_on_battery = false\n[Victim]\nmatch_app_id_contains = victim\n\
                            suspend_subtree_pattern = .\n",
        );
        let victim = spawn("sleep 60 & wait");
        let other = spawn("exec sleep 60");
        let (vp, op) = (victim.id() as i32, other.id() as i32);
        std::thread::sleep(Duration::from_millis(100));
        let kids = proc::subtree(vp, &regex::Regex::new(".").unwrap());
        assert_eq!(kids.len(), 1);
        let grandchild = kids[0];

        d.handle(Event::Upsert(Window::wayland(
            100,
            vp,
            Some("victim"),
            Some("Victim"),
        )));
        d.handle(Event::Upsert(Window::wayland(
            200,
            op,
            Some("other"),
            Some("Other"),
        )));
        d.handle(Event::Active(100));
        d.handle(Event::Active(200));
        assert_eq!(d.counts(), (1, 0));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('T'));
        assert_eq!(st(grandchild), Some('T'));
        assert_eq!(st(op), Some('S'));

        // resume_every = 2: woken for resume_for = 1, then stopped again
        let mut saw_running = false;
        for _ in 0..40 {
            run_for(&mut d, 100);
            if st(vp) == Some('S') {
                saw_running = true;
                break;
            }
        }
        assert!(saw_running);
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('T'));

        // Refocus resumes immediately, including the subtree
        d.handle(Event::Active(100));
        assert_ne!(st(vp), Some('T'));
        assert_eq!(proc::tests::wait_state(grandchild, 'S', 500), Some('S'));
        assert_eq!(d.counts(), (0, 0));

        // Focus flapping never stops it
        for _ in 0..50 {
            d.handle(Event::Active(200));
            d.handle(Event::Active(100));
        }
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('S'));

        // Focus to nothing (empty workspace) also suspends
        d.handle(Event::Active(0));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('T'));

        d.shutdown();
        assert_eq!(proc::tests::wait_state(vp, 'S', 500), Some('S'));
        reap(victim);
        reap(other);
    }

    #[test]
    fn battery_auto_suspend() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nresume_for = 1\n\
                            [Victim]\nmatch_app_id_contains = victim\n",
        );
        let (v1, v2, o) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        let (p1, p2, po) = (v1.id() as i32, v2.id() as i32, o.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        d.handle(Event::Upsert(Window::wayland(
            1,
            p1,
            Some("victim"),
            Some("V"),
        )));
        d.handle(Event::Upsert(Window::wayland(
            2,
            po,
            Some("other"),
            Some("O"),
        )));
        d.handle(Event::Upsert(Window::wayland(
            3,
            p2,
            Some("victim"),
            Some("V2"),
        )));
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        assert_eq!(st(p1), Some('S')); // On AC: untouched

        d.handle(Event::Power(true));
        run_for(&mut d, 1300);
        assert_eq!((st(p1), st(p2), st(po)), (Some('T'), Some('T'), Some('S')));

        d.handle(Event::Power(false));
        assert_eq!(proc::tests::wait_state(p1, 'S', 500), Some('S'));
        assert_eq!(proc::tests::wait_state(p2, 'S', 500), Some('S'));
        d.shutdown();
        for c in [v1, v2, o] {
            reap(c);
        }
    }

    #[test]
    fn exec_scripts_gate_suspension() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
                            [Fails]\nmatch_app_id_contains = fails\nexec_suspend = false\n\
                            [Script]\nmatch_app_id_contains = script\nsend_signals = false\n\
                            exec_suspend = echo s >> \"$WAYSUSPEND_STATE_DIR/log\"\n\
                            exec_resume = echo r >> \"$WAYSUSPEND_STATE_DIR/log\"\n",
        );
        let a = spawn("exec sleep 60");
        let pa = a.id() as i32;
        d.handle(Event::Upsert(Window::wayland(
            1,
            pa,
            Some("fails"),
            Some("F"),
        )));
        d.handle(Event::Upsert(Window::wayland(
            2,
            pa,
            Some("script"),
            Some("S"),
        )));
        d.handle(Event::Upsert(Window::wayland(
            3,
            0,
            Some("other"),
            Some("O"),
        )));
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        d.handle(Event::Active(3));
        run_for(&mut d, 1300);
        assert_eq!(st(pa), Some('S')); // exec_suspend failed / send_signals = false
        d.handle(Event::Active(2));
        let log = std::fs::read_to_string(state::dir().join("log")).unwrap();
        assert_eq!(log, "s\nr\n");
        reap(a);
    }

    fn add(d: &mut Daemon, id: WindowId, pid: i32, app: &str) {
        d.handle(Event::Upsert(Window::wayland(
            id,
            pid,
            Some(app),
            Some(app),
        )));
    }

    const LAUNCH_CONF: &str =
        "[Game]\nmatch_app_id_contains = game\ngame_mode = true\nsend_signals = false\n\
         [Launcher]\nmatch_app_id_contains = launcher\nsuspend_subtree_pattern = .\n\
         [App]\nmatch_app_id_contains = app\n";

    /// A launcher (e.g. Steam) whose subtree contains the game must not be
    /// frozen: that would stop the game (or block it on the launcher's pipe).
    #[test]
    fn game_launcher_is_spared() {
        let _g = state::tests::isolate();
        let mut d = daemon(LAUNCH_CONF);
        let launcher = spawn("sleep 60 & wait");
        let lp = launcher.id() as i32;
        std::thread::sleep(Duration::from_millis(150));
        let gp = proc::subtree(lp, &regex::Regex::new("sleep").unwrap())[0];
        add(&mut d, 1, lp, "launcher");
        add(&mut d, 2, gp, "game");
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 200);
        let states = (st(lp), st(gp));
        d.shutdown();
        reap(launcher);
        assert_eq!(states, (Some('S'), Some('S')));
    }

    /// Windows reported after game mode began (daemon started mid-game, an
    /// app opening in the background) are frozen too, after a short delay.
    #[test]
    fn game_freezes_late_windows() {
        let _g = state::tests::isolate();
        let mut d = daemon(LAUNCH_CONF);
        let (g, a) = (spawn("exec sleep 60"), spawn("exec sleep 60"));
        add(&mut d, 1, g.id() as i32, "game");
        d.handle(Event::Active(1));
        add(&mut d, 2, a.id() as i32, "app");
        run_for(&mut d, 200);
        let early = st(a.id() as i32);
        run_for(&mut d, 2200);
        let late = st(a.id() as i32);
        d.handle(Event::Active(0));
        d.handle(Event::Remove(1));
        let after = proc::tests::wait_state(a.id() as i32, 'S', 500);
        reap(a);
        reap(g);
        assert_eq!((early, late, after), (Some('S'), Some('T'), Some('S')));
    }

    /// Unplugging AC while focus is briefly on nothing must not queue the
    /// game itself for suspension.
    #[test]
    fn game_unplugged_during_grace() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Game]\nmatch_app_id_contains = game\ngame_mode = true\nresume_for = 1\nresume_every = 0\n",
        );
        let g = spawn("exec sleep 60");
        add(&mut d, 1, g.id() as i32, "game");
        d.handle(Event::Active(1));
        d.handle(Event::Active(0));
        d.handle(Event::Power(true));
        d.handle(Event::Active(1));
        run_for(&mut d, 1300);
        let s = st(g.id() as i32);
        d.shutdown();
        reap(g);
        assert_eq!(s, Some('S'));
    }

    /// Apps queued by unplugging during game mode aren't left queued on AC.
    #[test]
    fn game_plugged_back_in_leaves_nothing_queued() {
        let _g = state::tests::isolate();
        let mut d = daemon(LAUNCH_CONF);
        let (g, a, o) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        add(&mut d, 1, g.id() as i32, "game");
        add(&mut d, 3, o.id() as i32, "other");
        d.handle(Event::Active(1));
        add(&mut d, 2, a.id() as i32, "app");
        d.handle(Event::Power(true));
        d.handle(Event::Power(false));
        d.handle(Event::Active(3));
        let counts = d.counts();
        d.shutdown();
        reap(a);
        reap(g);
        reap(o);
        assert_eq!(counts, (0, 0));
    }

    /// Two rules for one process (launcher window -> game window).
    #[test]
    fn game_own_process_under_another_rule() {
        let _g = state::tests::isolate();
        let mut d = daemon(&LAUNCH_CONF.replace(
            "[Launcher]",
            "[Default]\nonly_on_battery = false\nsuspend_delay = 1\n[Launcher]",
        ));
        let g = spawn("exec sleep 60");
        let gp = g.id() as i32;
        add(&mut d, 1, gp, "launcher");
        add(&mut d, 2, gp, "game");
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        let s = st(gp);
        d.shutdown();
        reap(g);
        assert_eq!(s, Some('S'));
    }

    /// Never in state `T` for `ms` milliseconds (no periodic wake-up check
    /// is possible the other way round).
    fn stays(d: &mut Daemon, pid: i32, want: char, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            d.tick();
            if st(pid) != Some(want) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    const GAME_CONF: &str = "[Default]\nsuspend_delay = 5\nresume_every = 1\nresume_for = 1\n\
         [Browser]\nmatch_app_id_contains = browser\n\
         [Keep]\nmatch_app_id_contains = keep\nonly_on_battery = false\n\
         [Game]\nmatch_app_id_contains = game\ngame_mode = true\n";

    #[test]
    fn game_mode_freezes_others_and_releases_them() {
        let _g = state::tests::isolate();
        let mut d = daemon(GAME_CONF);
        let (b, k, g, t) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        let (pb, pk, pg, pt) = (b.id() as i32, k.id() as i32, g.id() as i32, t.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        add(&mut d, 1, pb, "browser");
        add(&mut d, 2, pk, "keep");
        add(&mut d, 3, pg, "game");
        add(&mut d, 4, pt, "terminal");
        d.handle(Event::Active(1));
        d.handle(Event::Active(3));
        assert!(d.game_mode());
        // Frozen at once (suspend_delay ignored), on AC despite only_on_battery
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        assert_eq!(proc::tests::wait_state(pk, 'T', 500), Some('T'));
        assert_eq!(st(pg), Some('S'));
        assert_eq!(d.counts(), (0, 2));
        // ... and not woken every resume_every = 1 s
        assert!(stays(&mut d, pb, 'T', 1600));
        assert_eq!(st(pk), Some('T'));

        // Leaving the game: Browser (only_on_battery, on AC) resumes; Keep
        // stays suspended, with its periodic wake-ups back
        d.handle(Event::Active(4));
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 500), Some('S'));
        assert_eq!(st(pk), Some('T'));
        assert_eq!(st(pg), Some('S')); // The game's own rule: only on battery
        assert_eq!(d.counts(), (0, 1));
        let mut woke = false;
        for _ in 0..30 {
            run_for(&mut d, 100);
            if st(pk) == Some('S') {
                woke = true;
                break;
            }
        }
        assert!(woke);

        d.shutdown();
        for c in [b, k, g, t] {
            reap(c);
        }
    }

    #[test]
    fn game_to_game_and_closing_the_game() {
        let _g = state::tests::isolate();
        let mut d = daemon(GAME_CONF);
        let (b, g1, g2) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        let (pb, p1, p2) = (b.id() as i32, g1.id() as i32, g2.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        add(&mut d, 1, pb, "browser");
        add(&mut d, 2, p1, "game-one");
        add(&mut d, 3, p2, "game-two");
        d.handle(Event::Active(2));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        assert_eq!(proc::tests::wait_state(p2, 'T', 500), Some('T'));

        // Switching games: the new one runs, the old one is frozen, the
        // browser is never resumed in between
        d.handle(Event::Active(3));
        assert!(d.game_mode());
        assert_eq!(proc::tests::wait_state(p2, 'S', 500), Some('S'));
        assert_eq!(st(pb), Some('T'));
        d.tick();
        assert_eq!(proc::tests::wait_state(p1, 'T', 500), Some('T'));
        assert_eq!(d.counts(), (0, 2));

        // The game closes: game mode ends, everything (on AC) resumes
        d.handle(Event::Remove(3));
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 500), Some('S'));
        assert_eq!(proc::tests::wait_state(p1, 'S', 500), Some('S'));
        assert_eq!(d.counts(), (0, 0));

        d.shutdown();
        for c in [b, g1, g2] {
            reap(c);
        }
    }

    #[test]
    fn game_mode_toggle() {
        let _g = state::tests::isolate();
        let mut d = daemon(GAME_CONF);
        let (b, a, g) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        let (pb, pa, pg) = (b.id() as i32, a.id() as i32, g.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        add(&mut d, 1, pb, "browser");
        add(&mut d, 2, pa, "emulator");
        add(&mut d, 3, pg, "game");

        // Nothing focused: nothing to toggle
        d.handle(Event::GameToggle);
        assert!(!d.game_mode());

        // Any app can be made a game
        d.handle(Event::Active(2));
        d.handle(Event::GameToggle);
        assert!(d.game_mode());
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        assert_eq!(st(pa), Some('S'));
        // It stays one across focus changes until toggled off
        d.handle(Event::Active(1));
        assert!(!d.game_mode());
        d.handle(Event::Active(2));
        assert!(d.game_mode());
        d.handle(Event::GameToggle);
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 500), Some('S'));

        // A game by rule can be toggled off and on again
        d.handle(Event::Active(3));
        assert!(d.game_mode());
        d.handle(Event::GameToggle);
        assert!(!d.game_mode());
        d.handle(Event::Active(1));
        d.handle(Event::Active(3));
        assert!(!d.game_mode());
        d.handle(Event::GameToggle);
        assert!(d.game_mode());

        d.shutdown();
        assert!(!d.game_mode());
        for c in [b, a, g] {
            reap(c);
        }
    }

    #[test]
    fn lost_backend_exits_3() {
        let mut d = daemon("[A]\nmatch_app_id_contains = a\n");
        assert!(matches!(
            d.handle(Event::Lost("x", "gone".into())),
            Flow::Exit(3)
        ));
        assert!(matches!(d.handle(Event::Signal(15)), Flow::Exit(0)));
    }

    #[test]
    fn game_focus_on_nothing_has_a_grace_period() {
        let _g = state::tests::isolate();
        let mut d = daemon(GAME_CONF);
        let (b, o, g) = (
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
            spawn("exec sleep 60"),
        );
        let (pb, po, pg) = (b.id() as i32, o.id() as i32, g.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        add(&mut d, 1, pb, "browser");
        add(&mut d, 2, po, "other");
        add(&mut d, 3, pg, "game");
        d.handle(Event::Active(3));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));

        // Briefly nothing focused, then the game again: nothing is thawed
        d.handle(Event::Active(0));
        assert!(d.game_mode());
        assert!(d.next_deadline().is_some());
        assert!(stays(&mut d, pb, 'T', 500));
        d.handle(Event::Active(3));
        assert!(d.game_mode());
        assert!(stays(&mut d, pb, 'T', 1500)); // Past the grace period
        assert_eq!(st(pg), Some('S'));
        // An unknown window id counts as nothing, and updates in between
        // (other windows changing) don't end the grace period either
        d.handle(Event::Active(99));
        add(&mut d, 4, 0, "late");
        assert!(d.game_mode());
        assert_eq!(st(pb), Some('T'));
        d.handle(Event::Active(3));
        assert!(stays(&mut d, pb, 'T', 300));

        // Nothing focused for longer than the grace period: game mode ends
        d.handle(Event::Active(0));
        assert!(stays(&mut d, pb, 'T', 1300));
        run_for(&mut d, 400);
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 300), Some('S'));
        assert_eq!(st(pg), Some('S')); // On AC, the game isn't suspended itself

        // A real other window: game mode ends at once
        d.handle(Event::Active(3));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        d.handle(Event::Active(2));
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 300), Some('S'));

        // Nothing, then another window that appears late (focus reported
        // before the window): game mode ends once it's known
        d.handle(Event::Active(3));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        d.handle(Event::Active(5));
        assert!(d.game_mode());
        add(&mut d, 5, po, "other");
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 300), Some('S'));

        d.shutdown();
        for c in [b, o, g] {
            reap(c);
        }
    }

    #[test]
    fn game_grace_then_other_window_and_on_battery() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\n\
             [Browser]\nmatch_app_id_contains = browser\n\
             [Game]\nmatch_app_id_contains = game\ngame_mode = true\n",
        );
        d.handle(Event::Power(true));
        let (b, g) = (spawn("exec sleep 60"), spawn("exec sleep 60"));
        let (pb, pg) = (b.id() as i32, g.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        add(&mut d, 1, pb, "browser");
        add(&mut d, 3, pg, "game");
        d.handle(Event::Active(3));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));

        // During the grace period the game itself isn't queued, even with
        // a suspend_delay shorter than the grace period
        d.handle(Event::Active(0));
        assert!(stays(&mut d, pg, 'S', 1200));
        // Then the browser is focused: it runs, and the game, which lost
        // focus, is suspended per its rule (on battery)
        d.handle(Event::Active(1));
        assert!(!d.game_mode());
        assert_eq!(proc::tests::wait_state(pb, 'S', 300), Some('S'));
        run_for(&mut d, 1200);
        assert_eq!(st(pg), Some('T'));

        // The game's window replaced by a new one (fullscreen toggle):
        // game -> game, nothing thawed
        d.handle(Event::Active(3));
        d.tick();
        assert_eq!(proc::tests::wait_state(pb, 'T', 500), Some('T'));
        assert_eq!(st(pg), Some('S'));
        add(&mut d, 4, pg, "game");
        d.handle(Event::Active(4));
        d.handle(Event::Remove(3));
        assert!(d.game_mode());
        assert!(stays(&mut d, pb, 'T', 300));
        assert_eq!(st(pg), Some('S'));

        d.shutdown();
        reap(b);
        reap(g);
    }
}
