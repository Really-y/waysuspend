//! Process utilities: PID-reuse-safe handles (pidfd), /proc parsing,
//! subtree discovery, protected processes, and app_id -> PID heuristics.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use regex::Regex;

use crate::state;

/// Log what would be done, without sending signals or running scripts.
pub static DRY_RUN: AtomicBool = AtomicBool::new(false);

static PROTECTED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

pub fn signame(sig: i32) -> &'static str {
    match sig {
        libc::SIGSTOP => "STOP",
        libc::SIGCONT => "CONT",
        _ => "?",
    }
}

/// Fields after "(comm)" in /proc/<pid>/stat: [0] = state (field 3),
/// [1] = ppid (field 4), [19] = starttime (field 22).
fn stat_fields(pid: i32) -> Option<Vec<String>> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1;
    Some(rest.split_whitespace().map(str::to_owned).collect())
}

/// Process start time in clock ticks since boot; 0 if it doesn't exist.
pub fn starttime(pid: i32) -> u64 {
    if pid <= 0 {
        return 0;
    }
    stat_fields(pid)
        .and_then(|f| f.get(19)?.parse().ok())
        .unwrap_or(0)
}

pub fn ppid(pid: i32) -> i32 {
    stat_fields(pid)
        .and_then(|f| f.get(1)?.parse().ok())
        .unwrap_or(0)
}

pub fn state(pid: i32) -> Option<char> {
    stat_fields(pid).and_then(|f| f.first()?.chars().next())
}

/// Command line with NUL separators replaced by spaces (as `pgrep -f` sees it).
pub fn cmdline(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let trimmed = raw.strip_suffix(b"\0").unwrap_or(&raw);
    Some(String::from_utf8_lossy(trimmed).replace('\0', " "))
}

pub fn protect(pid: i32) {
    if pid > 0 {
        let mut p = PROTECTED.lock().unwrap();
        if !p.contains(&pid) {
            p.push(pid);
        }
    }
}

/// Protect whatever we were started from. A stopped terminal would block our
/// log output, and with it the event loop that is supposed to resume it.
pub fn protect_ancestors() {
    let mut pid = unsafe { libc::getppid() };
    while pid > 1 {
        protect(pid);
        pid = ppid(pid);
    }
}

/// Processes we must never stop: init, ourselves, our parent, the compositor.
pub fn is_protected(pid: i32) -> bool {
    pid <= 1
        || pid == std::process::id() as i32
        || pid == unsafe { libc::getppid() }
        || PROTECTED.lock().unwrap().contains(&pid)
}

fn pidfd_open(pid: i32) -> Option<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn pidfd_send_signal(fd: &OwnedFd, sig: i32) -> i32 {
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        ) as i32
    }
}

/// A handle to a process that is robust against PID reuse.
#[derive(Debug)]
pub struct Proc {
    pub pid: i32,
    pub starttime: u64,
    pidfd: Option<OwnedFd>,
}

impl Proc {
    pub fn new(pid: i32) -> Proc {
        let start = starttime(pid);
        let mut pidfd = if pid > 0 { pidfd_open(pid) } else { None };
        // Guard against the PID being reused between reading starttime and opening the pidfd
        if pidfd.is_some() && starttime(pid) != start {
            pidfd = None;
        }
        Proc {
            pid,
            starttime: start,
            pidfd,
        }
    }

    /// Without a pidfd (verified by start time instead), to handle hundreds
    /// of processes without exhausting file descriptors.
    fn light(pid: i32) -> Proc {
        Proc {
            pid,
            starttime: starttime(pid),
            pidfd: None,
        }
    }

    /// Is this still the same process we started tracking, and running?
    pub fn alive(&self) -> bool {
        if self.pid <= 0 {
            return false;
        }
        match &self.pidfd {
            // Readable once the process has exited, even if not yet reaped
            Some(fd) => {
                let mut p = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut p, 1, 0) == 0 }
            }
            None => self.starttime != 0 && starttime(self.pid) == self.starttime,
        }
    }

    /// Send STOP/CONT; refuses protected and recycled PIDs.
    pub fn signal(&self, sig: i32) -> bool {
        self.pid > 0 && do_signal(self.pid, self.pidfd.as_ref(), self.starttime, sig)
    }
}

impl Clone for Proc {
    fn clone(&self) -> Self {
        Proc {
            pid: self.pid,
            starttime: self.starttime,
            pidfd: self.pidfd.as_ref().and_then(|fd| fd.try_clone().ok()),
        }
    }
}

fn do_signal(pid: i32, pidfd: Option<&OwnedFd>, start: u64, sig: i32) -> bool {
    if is_protected(pid) {
        log::warn!(
            "Refusing to send SIG{} to protected process {pid}",
            signame(sig)
        );
        return false;
    }
    if DRY_RUN.load(Ordering::Relaxed) {
        log::info!("[dry-run] kill -{} {pid}", signame(sig));
        return true;
    }

    // Write-ahead record for crash recovery
    if sig == libc::SIGSTOP {
        state::remember(pid, if start != 0 { start } else { starttime(pid) });
    }

    let ret = match pidfd {
        Some(fd) => pidfd_send_signal(fd, sig),
        None => {
            // Without a pidfd, verify the PID wasn't reused for another process
            if start != 0 && starttime(pid) != start {
                log::debug!("PID {pid} was reused; not signalling");
                state::forget(pid);
                return false;
            }
            unsafe { libc::kill(pid, sig) }
        }
    };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            log::debug!("kill -{} {pid} failed: {err}", signame(sig));
        }
        state::forget(pid);
        return false;
    }
    if sig == libc::SIGCONT {
        state::forget(pid);
    }
    true
}

fn numeric_dirs(path: &str) -> impl Iterator<Item = i32> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
}

/// Matching descendants of `root` (pgrep -fP semantics: descend only
/// through matching children), found with a single scan of /proc.
pub fn subtree(root: i32, pattern: &Regex) -> Vec<i32> {
    let matches = |pid| cmdline(pid).is_some_and(|c| pattern.is_match(&c));
    subtree_except(root, matches, |_| false)
}

/// Descendants of `root` that match, not descending into skipped ones.
pub fn subtree_except(
    root: i32,
    matches: impl Fn(i32) -> bool,
    skip: impl Fn(i32) -> bool,
) -> Vec<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for pid in numeric_dirs("/proc") {
        let parent = ppid(pid);
        if parent > 0 {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut result = Vec::new();
    let mut queue = VecDeque::from([root]);
    while let Some(parent) = queue.pop_front() {
        for &child in children.get(&parent).into_iter().flatten() {
            if !skip(child) && matches(child) {
                result.push(child);
                queue.push_back(child);
            }
        }
    }
    result
}

/// SIGSTOP the matching descendants of `root`, except skipped or protected
/// ones and what they started. Returns exactly the processes that were stopped
/// by this call: ones already stopped (e.g. a shell job, with Ctrl-Z) aren't
/// ours to resume.
pub fn stop_subtree(root: i32, pattern: &Regex, skip: impl Fn(i32) -> bool) -> Vec<Proc> {
    let matches = |pid| cmdline(pid).is_some_and(|c| pattern.is_match(&c));
    let pids = subtree_except(root, matches, |pid| skip(pid) || is_protected(pid));
    let stopped: Vec<Proc> = pids
        .into_iter()
        .filter(|&pid| state(pid) != Some('T'))
        .map(Proc::light)
        .filter(|p| p.signal(libc::SIGSTOP))
        .collect();
    if !stopped.is_empty() {
        log::debug!(
            "      kill -STOP subtree of {root}: {} process(es)",
            stopped.len()
        );
    }
    stopped
}

// ---- app_id -> PID heuristic, for protocols that don't expose PIDs ----

const STOP_SEGMENTS: &[&str] = &[
    "org",
    "com",
    "net",
    "io",
    "dev",
    "app",
    "apps",
    "desktop",
    "www",
    "github",
    "gitlab",
    "freedesktop",
    "kde",
    "gnome",
    "flathub",
];

fn basename_lower(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase()
}

fn name_matches(name: &str, candidates: &[String]) -> bool {
    !name.is_empty()
        && candidates.iter().any(|c| {
            // /proc/<pid>/comm is truncated to 15 bytes
            c == name || (name.len() == 15 && c.starts_with(name))
        })
}

fn app_score(pid: i32, candidates: &[String], escaped: &str) -> u32 {
    let mut score = 0;
    // systemd scopes: app-gnome-org.gnome.Nautilus-1234.scope, app-flatpak-<id>-N.scope
    if let Ok(cgroup) = fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        let lower = cgroup.to_ascii_lowercase();
        if [
            format!("-{escaped}-"),
            format!("-{escaped}@"),
            format!("-{escaped}.scope"),
        ]
        .iter()
        .any(|n| lower.contains(n.as_str()))
        {
            score += 2;
        }
    }
    if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
        if name_matches(&comm.trim().to_ascii_lowercase(), candidates) {
            return score + 1;
        }
    }
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if name_matches(&basename_lower(&exe.to_string_lossy()), candidates) {
            return score + 1;
        }
    }
    if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
        let argv0 = raw.split(|&b| b == 0).next().unwrap_or_default();
        if name_matches(&basename_lower(&String::from_utf8_lossy(argv0)), candidates) {
            return score + 1;
        }
    }
    score
}

/// Heuristically find the main process of a Wayland app_id; 0 if not found or ambiguous.
pub fn find_by_app_id(app_id: &str) -> i32 {
    if app_id.is_empty() {
        return 0;
    }
    let mut lower = app_id.to_ascii_lowercase();
    if let Some(s) = lower.strip_suffix(".desktop") {
        lower = s.to_owned();
    }
    // "org.telegram.desktop" -> also "telegram"; "org.kde.dolphin" -> "dolphin"
    let mut candidates = vec![lower.clone()];
    if lower.contains('.') {
        candidates.extend(
            lower
                .rsplit('.')
                .filter(|s| s.len() >= 2 && !STOP_SEGMENTS.contains(s))
                .map(str::to_owned),
        );
    }
    let escaped = lower.replace('-', "\\x2d");

    let uid = unsafe { libc::getuid() };
    let mut scores: HashMap<i32, u32> = HashMap::new();
    for pid in numeric_dirs("/proc") {
        if is_protected(pid) {
            continue;
        }
        let owned = fs::metadata(format!("/proc/{pid}"))
            .map(|m| std::os::unix::fs::MetadataExt::uid(&m) == uid)
            .unwrap_or(false);
        if !owned {
            continue;
        }
        let score = app_score(pid, &candidates, &escaped);
        if score > 0 {
            scores.insert(pid, score);
        }
    }
    let Some(&best) = scores.values().max() else {
        return 0;
    };

    // Keep only "roots" among the best (e.g. the browser, not its content processes)
    let roots: HashSet<i32> = scores
        .iter()
        .filter(|&(_, &s)| s == best)
        .map(|(&pid, _)| pid)
        .filter(|&pid| scores.get(&ppid(pid)).is_none_or(|&ps| ps < best))
        .collect();
    if roots.len() == 1 {
        *roots.iter().next().unwrap()
    } else {
        log::debug!(
            "app_id '{app_id}' maps to {} candidate processes; ambiguous, ignoring",
            roots.len()
        );
        0
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    pub fn spawn(cmd: &str) -> Child {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sh");
        c.args(["-c", cmd]).process_group(0);
        c.spawn().unwrap()
    }

    pub fn reap(mut child: Child) {
        let pid = child.id() as i32;
        unsafe {
            libc::kill(-pid, libc::SIGCONT);
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn wait_state(pid: i32, want: char, ms: u64) -> Option<char> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let st = state(pid);
            if st == Some(want) || Instant::now() > deadline {
                return st;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn basics() {
        let me = std::process::id() as i32;
        assert!(starttime(me) > 0);
        assert_eq!(starttime(0), 0);
        assert_eq!(ppid(me), unsafe { libc::getppid() });
        assert!(is_protected(me) && is_protected(1) && is_protected(0));
        assert!(!Proc::new(me).signal(libc::SIGSTOP));
    }

    #[test]
    fn pid_reuse_guard() {
        let _g = state::tests::isolate();
        let child = spawn("exec sleep 30");
        let pid = child.id() as i32;
        let p = Proc::new(pid);
        assert!(p.alive());
        assert!(p.signal(libc::SIGSTOP));
        assert_eq!(wait_state(pid, 'T', 2000), Some('T'));
        assert!(p.signal(libc::SIGCONT));
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(wait_state(pid, 'Z', 2000), Some('Z'));
        assert!(!p.alive()); // Exited, though its PID is still taken
        reap(child);
        assert!(!p.alive());
        assert!(!p.signal(libc::SIGCONT));
        let fake = Proc {
            pid: unsafe { libc::getppid() },
            starttime: 1,
            pidfd: None,
        };
        assert!(!fake.alive());
    }

    #[test]
    fn subtree_semantics() {
        let _g = state::tests::isolate();
        let root = spawn("sleep 31 & sh -c 'sleep 32 & wait' & wait");
        let pid = root.id() as i32;
        std::thread::sleep(Duration::from_millis(200));
        let all = Regex::new(".").unwrap();
        let everything = subtree(pid, &all);
        assert_eq!(everything.len(), 3);
        // Only descend through matching processes
        assert_eq!(subtree(pid, &Regex::new("^sleep").unwrap()).len(), 1);
        // Already stopped processes aren't reported as stopped by us
        let first = everything[0];
        assert!(Proc::light(first).signal(libc::SIGSTOP));
        assert_eq!(wait_state(first, 'T', 2000), Some('T'));
        let stopped = stop_subtree(pid, &all, |_| false);
        assert_eq!(stopped.len(), 2);
        assert!(stopped.iter().all(|p| p.pid != first));
        for &p in &everything {
            assert_eq!(wait_state(p, 'T', 2000), Some('T'));
        }
        assert!(Proc::light(first).signal(libc::SIGCONT));
        assert!(stopped.iter().all(|p| p.signal(libc::SIGCONT)));
        for &p in &everything {
            assert_eq!(wait_state(p, 'S', 2000), Some('S'));
        }
        reap(root);
    }

    #[test]
    fn app_id_heuristic() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("xsusrsapp");
        fs::copy("/bin/sleep", &exe).unwrap();
        let cmd = format!("exec {} 30", exe.display());
        let child = spawn(&cmd);
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while find_by_app_id("xsusrsapp") != pid && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(find_by_app_id("xsusrsapp"), pid);
        assert_eq!(find_by_app_id("org.example.XsusRsApp"), pid);
        assert_eq!(find_by_app_id("XsusRsApp.desktop"), pid);
        assert_eq!(find_by_app_id("nonexistent-app-xyz"), 0);
        assert_eq!(find_by_app_id(""), 0);
        let second = spawn(&cmd);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(find_by_app_id("xsusrsapp"), 0); // Ambiguous
        reap(second);
        reap(child);
    }
}
