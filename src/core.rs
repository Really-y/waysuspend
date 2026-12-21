//! Backend-agnostic core: which processes to stop and resume, and when.
//!
//! Life of an entry: Queued -> (exec_suspend) Suspending -> Suspended ->
//! (exec_resume) Resuming -> gone. Scripts run in the background, so a slow
//! one never delays resuming another application. Once exec_suspend has
//! succeeded, exec_resume always runs, whatever happens in between.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::backend::{Event, Tx};
use crate::config::{Rule, Rules};
use crate::exec::{self, ScriptEnv};
use crate::proc::{self, Proc};
use crate::state;
use crate::window::{Registry, Window, WindowId};

const DOWNCLOCK_SLICE: Duration = Duration::from_millis(100);
const DOWNCLOCK_UPDATE: Duration = Duration::from_secs(10);
/// How soon to retry stopping something whose previous script still runs.
const SCRIPT_RETRY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Will be stopped at this instant.
    Queued(Instant),
    /// exec_suspend is running; if cancelled, undo it once it's done.
    Suspending { cancelled: bool },
    /// Stopped; periodically woken at this instant (resume_every), if any.
    Suspended(Option<Instant>),
    /// exec_resume is running; SIGCONT follows.
    Resuming,
}

/// A window/process on its way to being suspended, or back.
#[derive(Debug)]
struct Entry {
    /// Shared, so that it survives a configuration reload.
    rule: Rc<Rule>,
    wm_name: String,
    app_id: String,
    wid: WindowId,
    pid: i32,
    proc: Proc,
    phase: Phase,
    /// Exactly the processes we stopped, main process first.
    stopped: Vec<Proc>,
}

impl Entry {
    /// Is this about the same thing as window `w` handled by `rule`?
    fn targets(&self, wid: WindowId, pid: i32, rule: &Rule) -> bool {
        if rule.send_signals {
            self.rule.send_signals && self.pid == pid
        } else {
            !self.rule.send_signals && self.wid == wid
        }
    }

    /// Queued or suspended, as opposed to being released.
    fn pending(&self) -> bool {
        !matches!(
            self.phase,
            Phase::Resuming | Phase::Suspending { cancelled: true }
        )
    }

    fn script_running(&self) -> bool {
        matches!(self.phase, Phase::Resuming | Phase::Suspending { .. })
    }
}

struct Downclocked {
    rule: Rc<Rule>,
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
    /// Exit statuses of finished scripts, by entry.
    script_tx: mpsc::Sender<(u64, i32)>,
    script_rx: mpsc::Receiver<(u64, i32)>,
    /// Main loop to wake when a script finishes.
    waker: Option<Tx>,
    downclocked: Vec<Downclocked>,
    slice_counter: u32,
    next_slice: Option<Instant>,
    next_downclock_update: Option<Instant>,
}

/// What the main loop should do after an event.
#[derive(Debug, PartialEq)]
pub enum Flow {
    Continue,
    /// Re-read the configuration (SIGHUP).
    Reload,
    Exit(i32),
}

impl Daemon {
    pub fn new(rules: Rules, backend_name: &'static str) -> Self {
        let (script_tx, script_rx) = mpsc::channel();
        Daemon {
            registry: Registry::default(),
            rules,
            on_battery: false,
            backend_name,
            entries: HashMap::new(),
            next_entry: 0,
            script_tx,
            script_rx,
            waker: None,
            downclocked: Vec::new(),
            slice_counter: 0,
            next_slice: None,
            next_downclock_update: None,
        }
    }

    /// Have `Event::Wake` sent to the main loop when `tick` is needed.
    pub fn set_waker(&mut self, tx: Tx) {
        self.waker = Some(tx);
    }

    pub fn rule_of(&self, w: &Window) -> Option<&Rc<Rule>> {
        self.rules.for_window(w)
    }

    pub fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Upsert(w) => self.registry.put(w),
            Event::Title(id, title) => {
                if let Some(w) = self.registry.get(id).cloned() {
                    self.registry.put(Window {
                        title: Some(title),
                        ..w
                    });
                }
            }
            Event::Remove(id) => self.window_removed(id),
            Event::Active(id) => self.set_active(id),
            Event::Power(on_battery) => self.power_changed(on_battery),
            Event::Lost(backend, reason) => {
                log::warn!(
                    "Backend '{backend}' lost: {reason}. Resuming all processes and exiting."
                );
                return Flow::Exit(crate::EXIT_BACKEND_LOST);
            }
            Event::Signal(libc::SIGHUP) => return Flow::Reload,
            Event::Signal(sig) => {
                log::debug!("Caught signal {sig}");
                return Flow::Exit(0);
            }
            Event::Wake => {}
        }
        Flow::Continue
    }

    // ---- focus ----

    /// Does the focused window, or the main window it belongs to, belong to `pid`?
    fn owns_focus(&self, pid: i32) -> bool {
        let id = self.registry.active_id();
        pid > 0
            && [self.registry.get(id), self.registry.main_window(id)]
                .into_iter()
                .flatten()
                .any(|w| w.pid == pid)
    }

    /// Main (non-transient) windows, in a stable order.
    fn main_windows(&self) -> Vec<Window> {
        let mut v: Vec<Window> = self
            .registry
            .iter()
            .filter(|w| self.registry.main_window(w.id).map(|m| m.id) == Some(w.id))
            .cloned()
            .collect();
        v.sort_by_key(|w| w.id);
        v
    }

    pub fn set_active(&mut self, id: WindowId) {
        let prev = self.registry.set_active(id);
        if prev == id {
            return;
        }
        let focused = self.registry.get(id).cloned();
        let active = self.registry.main_window(id).cloned();
        let prev = self.registry.main_window(prev).cloned();
        let info = |w: &Option<Window>| {
            w.as_ref().map_or("none".to_owned(), |w| {
                let title = w.title.as_deref().unwrap_or("");
                format!("{:#x} ({}) {title}", w.id, w.pid)
            })
        };
        log::debug!("Focus: {} -> {}", info(&prev), info(&active));

        // A dialog may belong to another process than its main window
        for w in [&focused, &active].into_iter().flatten() {
            self.resume_window(w);
        }
        if let Some(prev) = prev {
            if active.is_none_or(|a| a.id != prev.id) {
                self.leave_window(&prev);
            }
        }
    }

    fn window_removed(&mut self, id: WindowId) {
        let was_active = id != 0 && id == self.registry.active_id();
        let main = self.registry.main_window(id).cloned();
        self.registry.remove(id);

        // Entries keyed by PID may outlive their window (minimized to tray);
        // script-only ones are about the window, so they end with it.
        let gone: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| !e.rule.send_signals && e.wid == id)
            .map(|(&k, _)| k)
            .collect();
        self.release_all(gone);
        self.release_exited();

        // The process may have other windows left. If one of those is focused
        // next, this is undone long before the delay expires.
        if let Some(main) = main.filter(|_| was_active) {
            self.leave_window(&main);
        }
    }

    /// `w` was focused and no longer is (or no longer exists): suspend it. Its
    /// process may own several windows. If `w` itself doesn't decide what
    /// happens to the process, another window that matches a rule does.
    fn leave_window(&mut self, w: &Window) {
        let exists = self.registry.get(w.id).is_some();
        if exists {
            self.suspend_window(w);
            if self.rule_of(w).is_some_and(|r| r.send_signals) {
                return;
            }
        }
        if w.pid <= 0 {
            return;
        }
        let sibling = self.main_windows().into_iter().find(|s| {
            s.id != w.id && s.pid == w.pid && self.rule_of(s).is_some_and(|r| r.send_signals)
        });
        if let Some(s) = sibling {
            self.suspend_window(&s);
        }
    }

    fn resume_window(&mut self, w: &Window) {
        // Whichever rule or window of the process queued it: focusing any of
        // its windows must never leave the process stopped.
        let keys: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.wid == w.id || (w.pid > 0 && e.pid == w.pid && e.rule.send_signals))
            .map(|(&k, _)| k)
            .collect();
        self.release_all(keys);
        self.thaw(w.pid);
    }

    /// Resume `pid` and its descendants if they were stopped as part of
    /// another application's subtree (e.g. launched from a terminal).
    fn thaw(&mut self, pid: i32) {
        let has = |e: &Entry, pid| e.stopped.iter().any(|p| p.pid == pid);
        if pid <= 0 || !self.entries.values().any(|e| has(e, pid)) {
            return;
        }
        let mut family = proc::subtree_except(pid, |_| true, |_| false);
        family.push(pid);
        for e in self.entries.values_mut() {
            // Entries of the process itself are being released, script first
            if e.pid != pid {
                e.stopped.retain(|p| {
                    let thaw = family.contains(&p.pid);
                    if thaw {
                        p.signal(libc::SIGCONT);
                    }
                    !thaw
                });
            }
        }
    }

    // ---- suspending ----

    fn is_pending(&self, w: &Window, rule: &Rule) -> bool {
        self.entries
            .values()
            .any(|e| e.pending() && e.targets(w.id, w.pid, rule))
    }

    fn insert(&mut self, entry: Entry) {
        self.next_entry += 1;
        self.entries.insert(self.next_entry, entry);
    }

    fn enqueue(&mut self, w: &Window, rule: Rc<Rule>, delay: u16) {
        self.insert(Entry {
            rule,
            wm_name: w.title.clone().unwrap_or_default(),
            app_id: w.app_id.clone().unwrap_or_default(),
            wid: w.id,
            pid: w.pid,
            proc: Proc::new(w.pid),
            phase: Phase::Queued(Instant::now() + Duration::from_secs(delay as u64)),
            stopped: Vec::new(),
        });
    }

    fn suspend_window(&mut self, w: &Window) {
        let Some(rule) = self.rule_of(w).cloned() else {
            return;
        };
        if !self.on_battery && rule.only_on_battery {
            return;
        }
        let title = w.title.as_deref().unwrap_or("");
        if rule.send_signals {
            if w.pid <= 0 {
                log::debug!("Window {:#x} ({title}) has no known PID", w.id);
                return;
            }
            if self.owns_focus(w.pid) {
                return; // Another window of the same process is focused
            }
        }
        self.release_exited(); // The PID may have been recycled
        if self.is_pending(w, &rule) {
            return;
        }
        log::debug!(
            "Suspending window in {}s: {:#x} ({}): {title}",
            rule.delay,
            w.id,
            w.pid
        );
        let delay = rule.delay;
        self.enqueue(w, rule, delay);
    }

    /// Run a script in the background; `script_done` gets its exit status.
    fn start_script(&self, k: u64, script: &str) {
        let e = &self.entries[&k];
        let env = ScriptEnv {
            pid: e.pid,
            window_id: e.wid,
            wm_name: e.wm_name.clone(),
            app_id: e.app_id.clone(),
            backend: self.backend_name,
        };
        let (script, done, waker) = (
            script.to_owned(),
            self.script_tx.clone(),
            self.waker.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("script".into())
            .spawn(move || {
                let status = exec::run(&script, &env);
                let _ = done.send((k, status));
                if let Some(tx) = waker {
                    let _ = tx.send(Event::Wake);
                }
            });
        if let Err(e) = spawned {
            log::warn!("Cannot run script: {e}");
            let _ = self.script_tx.send((k, -1));
        }
    }

    fn script_done(&mut self, k: u64, status: i32) {
        let Some(e) = self.entries.get(&k) else {
            return;
        };
        match e.phase {
            Phase::Suspending { .. } if status != 0 => {
                log::debug!("exec_suspend failed; not stopping process {}", e.pid);
                self.entries.remove(&k);
            }
            Phase::Suspending { cancelled: true } => self.continue_entry(k),
            Phase::Suspending { cancelled: false } => self.finish_stop(k),
            Phase::Resuming => {
                if status != 0 {
                    log::debug!("exec_resume failed; resuming process {} anyway", e.pid);
                }
                self.finish_continue(k);
            }
            Phase::Queued(_) | Phase::Suspended(_) => {}
        }
    }

    /// Queued entry is due: run exec_suspend, if any, then SIGSTOP.
    fn stop_entry(&mut self, k: u64) {
        let e = &self.entries[&k];
        let rule = e.rule.clone();
        if rule.send_signals && (self.owns_focus(e.pid) || !e.proc.alive()) {
            log::debug!("Process {} is focused or gone; not stopping", e.pid);
            self.entries.remove(&k);
            return;
        }
        // Never let exec_suspend overtake an exec_resume of the same target
        let busy = self
            .entries
            .iter()
            .any(|(&o, x)| o != k && x.script_running() && x.targets(e.wid, e.pid, &rule));
        let phase = if busy {
            Phase::Queued(Instant::now() + SCRIPT_RETRY)
        } else {
            Phase::Suspending { cancelled: false }
        };
        self.entries.get_mut(&k).unwrap().phase = phase;
        if busy {
            return;
        }
        match &rule.exec_suspend {
            Some(script) => self.start_script(k, script),
            None => self.finish_stop(k),
        }
    }

    fn finish_stop(&mut self, k: u64) {
        let e = &self.entries[&k];
        let rule = e.rule.clone();
        let mut stopped = Vec::new();
        if rule.send_signals {
            // Stopping is safe even if the window is gone (e.g. minimized to
            // tray): the pidfd guarantees we only ever signal the same process.
            if self.owns_focus(e.pid) || !e.proc.signal(libc::SIGSTOP) {
                self.continue_entry(k); // Undo exec_suspend
                return;
            }
            log::debug!("kill -STOP {}", e.pid);
            stopped.push(e.proc.clone());
            if let Some(re) = &rule.subtree_regex {
                // E.g. the focused application was launched from this terminal
                stopped.extend(proc::stop_subtree(e.pid, re, |pid| self.owns_focus(pid)));
            }
        }
        let e = self.entries.get_mut(&k).unwrap();
        e.stopped = stopped;
        e.phase = Phase::Suspended(
            (rule.resume_every > 0)
                .then(|| Instant::now() + Duration::from_secs(rule.resume_every as u64)),
        );
    }

    // ---- resuming ----

    /// Undo an entry, however far it got.
    fn release(&mut self, k: u64) {
        let Some(e) = self.entries.get_mut(&k) else {
            return;
        };
        match &mut e.phase {
            Phase::Queued(_) => {
                log::debug!("Not suspending window {:#x} ({}) after all", e.wid, e.pid);
                self.entries.remove(&k);
            }
            Phase::Suspending { cancelled } => *cancelled = true,
            Phase::Suspended(_) => self.continue_entry(k),
            Phase::Resuming => {}
        }
    }

    fn release_all(&mut self, keys: Vec<u64>) {
        for k in keys {
            self.release(k);
        }
    }

    /// Release entries whose process exited.
    fn release_exited(&mut self) {
        let keys: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.rule.send_signals && !e.proc.alive())
            .map(|(&k, _)| k)
            .collect();
        self.release_all(keys);
    }

    /// Run exec_resume, if any, then SIGCONT; drops the entry.
    fn continue_entry(&mut self, k: u64) {
        let e = self.entries.get_mut(&k).unwrap();
        log::debug!("Resuming window {:#x} ({}): {}", e.wid, e.pid, e.wm_name);
        e.phase = Phase::Resuming;
        let rule = e.rule.clone();
        match &rule.exec_resume {
            Some(script) => self.start_script(k, script),
            None => self.finish_continue(k),
        }
    }

    fn finish_continue(&mut self, k: u64) {
        let Some(e) = self.entries.remove(&k) else {
            return;
        };
        // Subtree first, cf. Firefox
        for p in e.stopped.iter().rev() {
            // Another entry may have stopped it in its own right meanwhile
            if !self.is_stopped_by_entry(p.pid) {
                p.signal(libc::SIGCONT);
            }
        }
        if !e.stopped.is_empty() {
            log::debug!("kill -CONT {} ({} process(es))", e.pid, e.stopped.len());
        }
    }

    fn is_stopped_by_entry(&self, pid: i32) -> bool {
        self.entries
            .values()
            .any(|e| e.stopped.iter().any(|p| p.pid == pid))
    }

    /// Periodic wake-up (resume_every): continue for resume_for seconds.
    fn wake_entry(&mut self, k: u64) {
        let e = &self.entries[&k];
        log::debug!(
            "Periodic awaking {:#x} ({}) for {} seconds",
            e.wid,
            e.pid,
            e.rule.resume_for
        );
        if self.registry.get(e.wid).is_some_and(|w| w.pid == e.pid) && e.proc.alive() {
            let again = Entry {
                rule: e.rule.clone(),
                wm_name: e.wm_name.clone(),
                app_id: e.app_id.clone(),
                wid: e.wid,
                pid: e.pid,
                proc: e.proc.clone(),
                phase: Phase::Queued(
                    Instant::now() + Duration::from_secs(e.rule.resume_for as u64),
                ),
                stopped: Vec::new(),
            };
            self.insert(again);
        }
        self.continue_entry(k);
    }

    // ---- power and configuration ----

    fn power_changed(&mut self, on_battery: bool) {
        if on_battery == self.on_battery {
            return;
        }
        self.on_battery = on_battery;
        log::debug!(
            "AC power = {}; State changed. Suspending/resuming windows.",
            !on_battery as i32
        );
        if on_battery {
            self.release_exited();
            let active = self.registry.main_window(self.registry.active_id());
            let active = active.map(|w| w.id);
            for w in self.main_windows() {
                let Some(rule) = self.rule_of(&w).cloned() else {
                    continue;
                };
                if w.pid != 0
                    && Some(w.id) != active
                    && rule.auto_on_battery
                    && !(rule.send_signals && self.owns_focus(w.pid))
                    && !self.is_pending(&w, &rule)
                {
                    let delay = rule.resume_for;
                    self.enqueue(&w, rule, delay);
                }
            }
            self.start_downclocking();
        } else {
            // Resume whatever is only suspended on battery, including processes
            // whose window is gone (minimized to tray). Windows that want to be
            // suspended also when on AC (e.g. VirtualBox) stay as they are.
            let keys: Vec<u64> = self
                .entries
                .iter()
                .filter(|(_, e)| e.rule.only_on_battery)
                .map(|(&k, _)| k)
                .collect();
            self.release_all(keys);
            self.stop_downclocking();
        }
    }

    /// Switch to new rules: release everything handled by the old ones, then
    /// queue the currently unfocused windows the new rules match.
    pub fn reload(&mut self, rules: Rules) {
        self.release_all(self.entries.keys().copied().collect());
        self.stop_downclocking();
        self.rules = rules;
        log::info!("Configuration reloaded: {} rule(s)", self.rules.0.len());
        let active = self.registry.main_window(self.registry.active_id());
        let active = active.map(|w| w.id);
        for w in self.main_windows() {
            if Some(w.id) != active {
                self.suspend_window(&w);
            }
        }
        if self.on_battery {
            self.start_downclocking();
        }
    }

    // ---- downclocking: alternate STOP/CONT in 100 ms slices ----

    fn start_downclocking(&mut self) {
        if self.rules.any_downclocks() {
            self.next_slice = Some(Instant::now() + DOWNCLOCK_SLICE);
            self.update_downclocked();
        }
    }

    fn update_downclocked(&mut self) {
        self.next_downclock_update = Some(Instant::now() + DOWNCLOCK_UPDATE);
        for w in self.main_windows() {
            let Some(rule) = self.rule_of(&w).cloned() else {
                continue;
            };
            if w.pid <= 0
                || rule.downclock_on_battery == 0
                || self.downclocked.iter().any(|d| d.pid == w.pid)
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
                    d.sleep_until = Some(counter + d.rule.downclock_on_battery as u32);
                    true
                }
                Some(until) if counter >= until => {
                    // Don't resume what the main mechanism has fully suspended
                    if !self.is_stopped_by_entry(d.pid) {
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
        for d in std::mem::take(&mut self.downclocked) {
            if d.sleep_until.is_some() {
                log::debug!("Normal-clocking {:#x} ({})", d.wid, d.pid);
                if !self.is_stopped_by_entry(d.pid) {
                    d.proc.signal(libc::SIGCONT);
                }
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
            Phase::Suspending { .. } | Phase::Resuming => None,
        });
        entries
            .chain(self.next_slice)
            .chain(self.next_downclock_update)
            .chain(state::flush_deadline())
            .min()
    }

    /// Run everything that is due.
    pub fn tick(&mut self) {
        while let Ok((k, status)) = self.script_rx.try_recv() {
            self.script_done(k, status);
        }
        let now = Instant::now();
        let mut due: Vec<(u64, bool)> = self
            .entries
            .iter()
            .filter_map(|(&k, e)| match e.phase {
                Phase::Queued(t) if t <= now => Some((k, true)),
                Phase::Suspended(Some(t)) if t <= now => Some((k, false)),
                _ => None,
            })
            .collect();
        due.sort_unstable();
        for (k, queued) in due {
            if queued {
                self.stop_entry(k);
            } else {
                self.wake_entry(k);
            }
        }
        if self.next_slice.is_some_and(|t| t <= now) {
            self.next_slice = Some(now + DOWNCLOCK_SLICE);
            self.downclock_slice();
        }
        if self.next_downclock_update.is_some_and(|t| t <= now) {
            self.update_downclocked();
        }
        state::flush_if_due();
    }

    /// Resume everything we stopped, waiting for scripts to finish.
    pub fn shutdown(&mut self) {
        self.stop_downclocking();
        self.release_all(self.entries.keys().copied().collect());
        // At most a running exec_suspend, then its exec_resume
        let deadline = Instant::now() + 2 * exec::TIMEOUT + Duration::from_secs(1);
        while !self.entries.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok((k, status)) = self.script_rx.recv_timeout(left) else {
                break;
            };
            self.script_done(k, status);
        }
        for k in self.entries.keys().copied().collect::<Vec<_>>() {
            self.finish_continue(k);
        }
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
        d.shutdown(); // Waits for the script
        let log = std::fs::read_to_string(state::dir().join("log")).unwrap();
        assert_eq!(log, "s\nr\n");
        reap(a);
    }

    #[test]
    fn lost_backend_exits_3() {
        let mut d = daemon("[A]\nmatch_app_id_contains = a\n");
        assert!(matches!(
            d.handle(Event::Lost("x", "gone".into())),
            Flow::Exit(3)
        ));
        assert!(matches!(d.handle(Event::Signal(15)), Flow::Exit(0)));
        assert!(matches!(
            d.handle(Event::Signal(libc::SIGHUP)),
            Flow::Reload
        ));
    }

    #[test]
    fn focused_process_is_never_stopped() {
        let _g = state::tests::isolate();
        // A title rule matches only one of the process's two windows
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
             [Tube]\nmatch_wm_name_contains = YouTube\n",
        );
        let (v, o) = (spawn("exec sleep 60"), spawn("exec sleep 60"));
        let (vp, op) = (v.id() as i32, o.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        let win = |id, pid, title| Window::wayland(id, pid, Some("firefox"), Some(title));
        d.handle(Event::Upsert(win(1, vp, "YouTube - Firefox")));
        d.handle(Event::Upsert(win(2, vp, "Docs - Firefox")));
        d.handle(Event::Upsert(win(3, op, "Other")));

        // Switching to the process's other window must not stop it
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('S'));
        assert_eq!(d.counts(), (0, 0));

        // Queued, then focus lands on the unmatched window before the delay
        d.handle(Event::Active(1));
        d.handle(Event::Active(3));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('S'));

        // Leaving the process altogether, from its unmatched window, suspends it
        d.handle(Event::Active(3));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('T'));
        d.handle(Event::Active(2));
        assert_eq!(proc::tests::wait_state(vp, 'S', 500), Some('S'));
        assert_eq!(d.counts(), (0, 0));
        d.shutdown();
        reap(v);
        reap(o);
    }

    #[test]
    fn closing_a_focused_window_suspends_the_rest_of_the_process() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nresume_every = 0\nonly_on_battery = false\n\
             [Victim]\nmatch_app_id_contains = victim\n",
        );
        let v = spawn("exec sleep 60");
        let vp = v.id() as i32;
        let win = |id, pid, app| Window::wayland(id, pid, Some(app), None);
        for w in [win(1, vp, "victim"), win(2, vp, "victim"), win(3, 0, "x")] {
            d.handle(Event::Upsert(w));
        }
        // Focus goes to its other window: nothing to suspend
        d.handle(Event::Active(1));
        d.handle(Event::Remove(1));
        d.handle(Event::Active(2));
        assert_eq!(d.counts(), (0, 0));
        // Focus goes elsewhere
        d.handle(Event::Upsert(win(1, vp, "victim")));
        d.handle(Event::Remove(2));
        d.handle(Event::Active(3));
        assert_eq!(d.counts(), (1, 0));
        // The last window is gone: nothing left that matches
        d.handle(Event::Active(1));
        d.handle(Event::Remove(1));
        d.handle(Event::Active(3));
        assert_eq!(d.counts(), (0, 0));
        reap(v);
    }

    #[test]
    fn subtree_respects_focus_and_foreign_stops() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
             [Terminal]\nmatch_app_id_contains = term\nsuspend_subtree_pattern = .\n",
        );
        // A terminal with a job stopped by the user and a graphical application
        // that has a child of its own
        let t = spawn("sleep 61 & sh -c 'sleep 62 & wait' & wait");
        let tp = t.id() as i32;
        std::thread::sleep(Duration::from_millis(150));
        let find = |re: &str| {
            let all = proc::subtree(tp, &regex::Regex::new(".").unwrap());
            let re = regex::Regex::new(re).unwrap();
            let mut hits = all
                .into_iter()
                .filter(|&p| re.is_match(&proc::cmdline(p).unwrap()));
            hits.next().unwrap()
        };
        let (job, gui, gui_child) = (find("^sleep 61"), find("^sh"), find("^sleep 62"));
        unsafe { libc::kill(job, libc::SIGSTOP) };
        d.handle(Event::Upsert(Window::wayland(1, tp, Some("term"), None)));
        d.handle(Event::Upsert(Window::wayland(2, gui, Some("gui"), None)));
        d.handle(Event::Upsert(Window::wayland(3, 0, Some("other"), None)));

        // The focused application and its children survive their terminal
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1200);
        assert_eq!(st(tp), Some('T'));
        assert_eq!((st(gui), st(gui_child)), (Some('S'), Some('S')));

        // Stopped along with the terminal, it's resumed alone when focused
        d.handle(Event::Active(1));
        d.handle(Event::Active(3));
        run_for(&mut d, 1200);
        assert_eq!((st(gui), st(gui_child)), (Some('T'), Some('T')));
        d.handle(Event::Active(2));
        assert_eq!(proc::tests::wait_state(gui, 'S', 500), Some('S'));
        assert_eq!(proc::tests::wait_state(gui_child, 'S', 500), Some('S'));
        assert_eq!(st(tp), Some('T'));

        // The job stopped by the user isn't ours to resume
        d.handle(Event::Active(1));
        assert_eq!(proc::tests::wait_state(tp, 'S', 500), Some('S'));
        assert_eq!(st(job), Some('T'));
        reap(t);
    }

    /// Random events, with all delays skipped: the focused process must never
    /// be left stopped, and nothing at all after shutdown.
    #[test]
    fn random_events_keep_invariants() {
        let _g = state::tests::isolate();
        let conf = |a: &str| {
            format!(
                "[Default]\nonly_on_battery = false\n\
                 [Title]\nmatch_wm_name_contains = {a}\nsuspend_subtree_pattern = .\n\
                 [Script]\nmatch_app_id_contains = p1\nexec_suspend = true\nexec_resume = true\n\
                 [Battery]\nmatch_app_id_contains = p2\nonly_on_battery = true\n\
                 downclock_on_battery = 1\n\
                 [Rest]\nmatch_app_id_contains = p0\nsuspend_subtree_pattern = sleep\n"
            )
        };
        let mut d = daemon(&conf("odd"));
        // The first process is the parent of the last one
        let procs: Vec<_> = ["sleep 63 & wait", "exec sleep 60", "exec sleep 60"]
            .iter()
            .map(|c| spawn(c))
            .collect();
        std::thread::sleep(Duration::from_millis(100));
        let mut pids: Vec<i32> = procs.iter().map(|p| p.id() as i32).collect();
        pids.extend(proc::subtree(pids[0], &regex::Regex::new(".").unwrap()));
        assert_eq!(pids.len(), 4);

        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) % n
        };
        let mut stops = 0;
        for step in 0..4000 {
            let id = rnd(8) + 1; // Two windows per process
            let n = (id % 4) as usize;
            match rnd(20) {
                0..=8 => {
                    let title = if rnd(2) == 0 { "odd" } else { "even" };
                    let app = format!("p{n}");
                    d.handle(Event::Upsert(Window::wayland(
                        id,
                        pids[n],
                        Some(&app),
                        Some(title),
                    )));
                    d.handle(Event::Active(id));
                }
                9 => {
                    d.handle(Event::Active(0));
                }
                10 | 11 => {
                    d.handle(Event::Remove(id));
                }
                12 => {
                    d.handle(Event::Power(rnd(2) == 0));
                }
                13 if step % 5 == 0 => {
                    let title = if rnd(2) == 0 { "odd" } else { "even" };
                    d.reload(parse_str(&conf(title)).0);
                }
                _ => {
                    let now = Instant::now();
                    for e in d.entries.values_mut() {
                        match &mut e.phase {
                            Phase::Queued(t) | Phase::Suspended(Some(t)) => *t = now,
                            _ => {}
                        }
                    }
                    d.next_slice = d.next_slice.map(|_| now);
                    d.tick();
                }
            }
            stops += pids.iter().filter(|&&p| st(p) == Some('T')).count();
            // Let its exec_resume finish, if it has one
            let focused = d.registry.get(d.registry.active_id()).map(|w| w.pid);
            let Some(pid) = focused else { continue };
            let resuming = |d: &Daemon| d.entries.values().any(|e| e.script_running());
            while st(pid) == Some('T') && resuming(&d) {
                std::thread::sleep(Duration::from_millis(1));
                while let Ok((k, status)) = d.script_rx.try_recv() {
                    d.script_done(k, status);
                }
            }
            let downclocked = d.downclocked.iter().any(|c| c.pid == pid);
            assert!(
                st(pid) != Some('T') || downclocked,
                "step {step}: focused {pid} stopped\n{:#?}",
                d.entries
            );
        }
        assert!(stops > 1000, "hardly anything was suspended: {stops}");
        d.shutdown();
        assert_eq!(d.counts(), (0, 0));
        for &p in &pids {
            assert_eq!(proc::tests::wait_state(p, 'S', 500), Some('S'));
        }
        state::flush();
        assert!(!state::dir().join("stopped").exists());
        for p in procs {
            reap(p);
        }
    }

    #[test]
    fn scripts_are_paired_and_do_not_block() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
             send_signals = false\n\
             exec_suspend = sleep 0.5; echo s >> \"$WAYSUSPEND_STATE_DIR/$APP_ID\"\n\
             exec_resume = echo r >> \"$WAYSUSPEND_STATE_DIR/$APP_ID\"\n\
             [Vm]\nmatch_app_id_contains = vm\n",
        );
        let log = |app| std::fs::read_to_string(state::dir().join(app)).unwrap_or_default();
        let win = |id, app| Window::wayland(id, 0, Some(app), None);
        for w in [win(1, "vm1"), win(2, "vm2"), win(3, "other")] {
            d.handle(Event::Upsert(w));
        }
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        d.handle(Event::Active(3));
        std::thread::sleep(Duration::from_millis(1000));
        let t = Instant::now();
        d.tick(); // Both scripts start
        d.handle(Event::Active(1)); // Refocused while exec_suspend is running
        d.handle(Event::Active(3)); // ... and left again
        assert!(t.elapsed() < Duration::from_millis(200), "scripts block");
        run_for(&mut d, 800);
        assert_eq!((log("vm1"), log("vm2")), ("s\nr\n".into(), "s\n".into()));
        // Closing the window of a suspended one undoes it, too
        d.handle(Event::Remove(2));
        run_for(&mut d, 1200);
        assert_eq!(log("vm2"), "s\nr\n");
        d.shutdown();
        assert_eq!(log("vm1"), "s\nr\ns\nr\n");
        assert_eq!(d.counts(), (0, 0));
    }

    #[test]
    fn ac_resumes_process_without_window() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nauto_suspend_on_battery = false\n\
             [Victim]\nmatch_app_id_contains = victim\n",
        );
        let (v, o) = (spawn("exec sleep 60"), spawn("exec sleep 60"));
        let (vp, op) = (v.id() as i32, o.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        d.handle(Event::Power(true));
        d.handle(Event::Upsert(Window::wayland(1, vp, Some("victim"), None)));
        d.handle(Event::Upsert(Window::wayland(2, op, Some("other"), None)));
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        assert_eq!(st(vp), Some('T'));
        // Minimized to tray: the window goes, the (stopped) process stays
        d.handle(Event::Remove(1));
        assert_eq!(d.counts(), (0, 1));
        d.handle(Event::Power(false));
        assert_eq!(proc::tests::wait_state(vp, 'S', 500), Some('S'));
        assert_eq!(d.counts(), (0, 0));
        d.shutdown();
        reap(v);
        reap(o);
    }

    #[test]
    fn exited_processes_are_forgotten() {
        let _g = state::tests::isolate();
        let mut d = daemon(
            "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
             [Victim]\nmatch_app_id_contains = victim\n",
        );
        let v = spawn("exec sleep 60");
        let vp = v.id() as i32;
        std::thread::sleep(Duration::from_millis(50));
        d.handle(Event::Upsert(Window::wayland(1, vp, Some("victim"), None)));
        d.handle(Event::Upsert(Window::wayland(2, 0, Some("other"), None)));
        d.handle(Event::Active(1));
        d.handle(Event::Active(2));
        run_for(&mut d, 1300);
        assert_eq!(d.counts(), (0, 1));
        reap(v);
        d.handle(Event::Remove(1));
        assert_eq!(d.counts(), (0, 0));
    }

    #[test]
    fn reload_applies_new_rules() {
        let _g = state::tests::isolate();
        let conf = |app: &str| {
            format!(
                "[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n\
                 [R]\nmatch_app_id_contains = {app}\n"
            )
        };
        let mut d = daemon(&conf("alpha"));
        let (a, b) = (spawn("exec sleep 60"), spawn("exec sleep 60"));
        let (ap, bp) = (a.id() as i32, b.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        d.handle(Event::Upsert(Window::wayland(1, ap, Some("alpha"), None)));
        d.handle(Event::Upsert(Window::wayland(2, bp, Some("beta"), None)));
        d.handle(Event::Upsert(Window::wayland(3, 0, Some("term"), None)));
        d.handle(Event::Active(1));
        d.handle(Event::Active(3));
        run_for(&mut d, 1300);
        assert_eq!((st(ap), st(bp)), (Some('T'), Some('S')));

        let (rules, errs) = parse_str(&conf("beta"));
        assert!(errs.is_empty());
        d.reload(rules);
        assert_eq!(proc::tests::wait_state(ap, 'S', 500), Some('S'));
        run_for(&mut d, 1300);
        assert_eq!((st(ap), st(bp)), (Some('S'), Some('T')));
        d.shutdown();
        reap(a);
        reap(b);
    }
}
