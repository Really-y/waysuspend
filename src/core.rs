//! Backend-agnostic core: which processes to stop and resume, and when.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::backend::Event;
use crate::config::Rules;
use crate::exec::{self, ScriptEnv};
use crate::proc::{self, Proc};
use crate::state;
use crate::window::{Registry, Window, WindowId};

const DOWNCLOCK_SLICE: Duration = Duration::from_millis(100);
const DOWNCLOCK_UPDATE: Duration = Duration::from_secs(10);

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
}

/// What the main loop should do after an event.
pub enum Flow {
    Continue,
    /// Re-read the configuration (SIGHUP).
    Reload,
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
        }
    }

    pub fn rule_of(&self, w: &Window) -> Option<usize> {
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
            Event::Remove(id) => {
                // Entries keyed by PID may outlive their window (minimized to
                // tray), but not their process; script-only entries are keyed
                // by the window and can't be refocused once it's gone.
                self.registry.remove(id);
                self.prune_entries(id);
            }
            Event::Active(id) => self.set_active(id),
            Event::Power(on_battery) => self.power_changed(on_battery),
            Event::Lost(backend, reason) => {
                log::warn!(
                    "Backend '{backend}' lost: {reason}. Resuming all processes and exiting."
                );
                return Flow::Exit(crate::EXIT_BACKEND_LOST);
            }
            Event::Signal(libc::SIGHUP) => {
                log::debug!("Caught SIGHUP; reloading configuration");
                return Flow::Reload;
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
        let prev = self.registry.main_window(prev).cloned();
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
        if self.same_process(active.as_ref(), prev.as_ref()) {
            return;
        }
        if let Some(w) = &active {
            self.resume_window(w);
        }
        if let Some(w) = &prev {
            self.suspend_window(w);
        }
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

    /// PID of the focused window (whatever its type), if known.
    fn active_pid(&self) -> Option<i32> {
        self.registry
            .get(self.registry.active_id())
            .map(|w| w.pid)
            .filter(|&p| p > 0)
    }

    /// Entries that resuming `w` must release: those of its window, and every
    /// signalling entry of its process, whichever rule queued it. A process
    /// may own windows matched by different rules (or by none, e.g. a title
    /// rule): focusing any of them must never leave the process stopped.
    fn entries_of(&self, w: &Window) -> Vec<u64> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                e.wid == w.id || (w.pid > 0 && e.pid == w.pid && self.rules.0[e.rule].send_signals)
            })
            .map(|(&k, _)| k)
            .collect()
    }

    fn resume_window(&mut self, w: &Window) {
        for k in self.entries_of(w) {
            if matches!(self.entries[&k].phase, Phase::Queued(_)) {
                log::debug!(
                    "Removing window {:#x} ({}) from suspension queue: {}",
                    w.id,
                    w.pid,
                    w.title.as_deref().unwrap_or("")
                );
                self.entries.remove(&k);
            } else {
                log::debug!(
                    "Resuming window {:#x} ({}): {}",
                    w.id,
                    w.pid,
                    w.title.as_deref().unwrap_or("")
                );
                self.continue_entry(k);
            }
        }
    }

    /// Drop entries whose process exited (so a recycled PID isn't mistaken for
    /// an already suspended one) and script-only entries of a closed window.
    fn prune_entries(&mut self, removed: WindowId) {
        self.entries.retain(|_, e| {
            let by_pid = self.rules.0[e.rule].send_signals;
            let keep = if by_pid {
                e.proc.alive()
            } else {
                e.wid != removed
            };
            if !keep {
                log::debug!("Forgetting window {:#x} ({}): gone", e.wid, e.pid);
            }
            keep
        });
    }

    fn enqueue(&mut self, w: &Window, rule: usize, delay: u16) {
        let entry = Entry {
            rule,
            wm_name: w.title.clone().unwrap_or_default(),
            app_id: w.app_id.clone().unwrap_or_default(),
            wid: w.id,
            pid: w.pid,
            proc: Proc::new(w.pid),
            phase: Phase::Queued(Instant::now() + Duration::from_secs(delay as u64)),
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
        if r.send_signals && self.active_pid() == Some(w.pid) {
            log::debug!(
                "Window {:#x} ({}): its process owns the focused window; not suspending",
                w.id,
                w.pid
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
        let delay = r.delay;
        self.enqueue(w, rule, delay);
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
        if r.send_signals && self.active_pid() == Some(e.pid) {
            // Focus moved to another window of the same process meanwhile
            log::debug!("Process {} owns the focused window; not stopping", e.pid);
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
        let wake = (r.resume_every > 0)
            .then(|| Instant::now() + Duration::from_secs(r.resume_every as u64));
        self.entries.get_mut(&k).unwrap().phase = Phase::Suspended(wake);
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
            if on_battery
                && r.auto_on_battery
                && self.find_entry(w, rule, true).is_none()
                && self.find_entry(w, rule, false).is_none()
            {
                let delay = r.resume_for;
                self.enqueue(w, rule, delay);
            }
        }
        if !on_battery {
            // Resume whatever is only suspended on battery, including processes
            // whose window is gone (minimized to tray). Windows that want to be
            // suspended also when on AC (e.g. VirtualBox) stay as they are.
            let keys: Vec<u64> = self
                .entries
                .iter()
                .filter(|(_, e)| self.rules.0[e.rule].only_on_battery)
                .map(|(&k, _)| k)
                .collect();
            for k in keys {
                if matches!(self.entries[&k].phase, Phase::Queued(_)) {
                    self.entries.remove(&k);
                } else {
                    self.continue_entry(k);
                }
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
        state::flush_if_due();
    }

    /// Switch to new rules: resume everything stopped under the old ones, then
    /// queue the currently unfocused windows the new rules match.
    pub fn reload(&mut self, rules: Rules) {
        self.shutdown();
        self.rules = rules;
        log::info!("Configuration reloaded: {} rule(s)", self.rules.0.len());
        let active = self
            .registry
            .main_window(self.registry.active_id())
            .cloned();
        let windows: Vec<Window> = self
            .registry
            .iter()
            .filter(|w| self.registry.main_window(w.id).map(|m| m.id) == Some(w.id))
            .cloned()
            .collect();
        for w in &windows {
            if !self.same_process(Some(w), active.as_ref()) {
                self.suspend_window(w);
            }
        }
        if self.on_battery && self.rules.any_downclocks() {
            self.next_slice = Some(Instant::now() + DOWNCLOCK_SLICE);
            self.update_downclocked();
        }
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

        // Suspended via the matched window; focusing the unmatched one resumes
        d.handle(Event::Active(1));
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
