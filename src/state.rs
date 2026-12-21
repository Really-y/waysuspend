//! Crash-recovery state. Every process we SIGSTOP is recorded in
//! `$XDG_RUNTIME_DIR/waysuspend/stopped` *before* it is stopped, so that if
//! waysuspend dies (SIGKILL, OOM, panic, compositor gone) the next run or
//! `waysuspend --resume-all` can SIGCONT it instead of leaving it frozen.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::proc;

struct State {
    dir: PathBuf,
    stopped: HashMap<i32, u64>,
    persisted: HashSet<i32>,
    lock: Option<File>,
    touched: bool,
    flush_due: Option<Instant>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("WAYSUSPEND_STATE_DIR")
        .or_else(|| std::env::var_os("XSUSPENDER_STATE_DIR"))
        .filter(|d| !d.is_empty())
    {
        return PathBuf::from(d);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    runtime.join("waysuspend")
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(|| {
        let dir = dir();
        let _ = fs::create_dir_all(&dir);
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        State {
            dir,
            stopped: HashMap::new(),
            persisted: HashSet::new(),
            lock: None,
            touched: false,
            flush_due: None,
        }
    });
    f(st)
}

fn file(st: &State) -> PathBuf {
    st.dir.join("stopped")
}

/// Take the per-session single-instance lock. False if another instance holds it.
pub fn lock() -> bool {
    with(|st| {
        let path = st.dir.join("lock");
        let f = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                log::warn!("Cannot open lock file {}: {e}", path.display());
                return true; // Don't refuse to run because of an unwritable runtime dir
            }
        };
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return false;
        }
        // Our PID, for --toggle-game-mode
        let _ = f.set_len(0);
        let _ = (&f).write_all(format!("{}\n", std::process::id()).as_bytes());
        st.lock = Some(f);
        true
    })
}

/// PID of the running instance (holder of the lock), if any.
pub fn running_pid() -> Option<i32> {
    let f = File::open(dir().join("lock")).ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return None; // Nobody holds the lock
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut &f, &mut text).ok()?;
    text.trim().parse().ok().filter(|&pid: &i32| pid > 0)
}

pub fn remember(pid: i32, starttime: u64) {
    with(|st| {
        st.stopped.insert(pid, starttime);
        st.touched = true;
        if !st.persisted.contains(&pid) {
            flush_locked(st); // Write-ahead
        }
    })
}

pub fn forget(pid: i32) {
    with(|st| {
        // Removals are written lazily, coalescing e.g. downclocking's STOP/CONT
        // cycles; a stale entry is harmless (start time is verified on recovery)
        if st.stopped.remove(&pid).is_some() && st.flush_due.is_none() {
            st.flush_due = Some(Instant::now() + Duration::from_secs(1));
        }
    })
}

/// When the next lazy flush is due, if any.
pub fn flush_deadline() -> Option<Instant> {
    with(|st| st.flush_due)
}

pub fn flush_if_due() {
    with(|st| {
        if st.flush_due.is_some_and(|t| t <= Instant::now()) {
            flush_locked(st);
        }
    })
}

pub fn flush() {
    with(flush_locked);
}

fn flush_locked(st: &mut State) {
    st.flush_due = None;
    // Only the instance owning the state may rewrite it: a concurrent
    // `waysuspend --list-windows` must not clobber the daemon's record.
    if st.lock.is_none() && !st.touched {
        return;
    }
    let path = file(st);
    st.persisted.clear();
    if st.stopped.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    let mut out = String::new();
    for (pid, start) in &st.stopped {
        out.push_str(&format!("{pid} {start}\n"));
        st.persisted.insert(*pid);
    }
    // Atomic replace
    let tmp = path.with_extension("tmp");
    let res = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(out.as_bytes()))
        .and_then(|_| fs::rename(&tmp, &path));
    if let Err(e) = res {
        log::warn!("Cannot write state file: {e}");
    }
}

/// SIGCONT every recorded process that is still the very same process.
pub fn recover() -> usize {
    let path = with(|st| file(st));
    let Ok(text) = fs::read_to_string(&path) else {
        return 0;
    };
    let mut n = 0;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(Ok(pid)), Some(Ok(start))) = (
            it.next().map(str::parse::<i32>),
            it.next().map(str::parse::<u64>),
        ) else {
            continue;
        };
        if pid <= 1 || proc::starttime(pid) != start {
            continue; // Never resume a PID-reusing stranger
        }
        if unsafe { libc::kill(pid, libc::SIGCONT) } == 0 {
            log::info!("Recovered (SIGCONT) process {pid} left stopped by a previous run");
            n += 1;
        }
    }
    let _ = fs::remove_file(&path);
    with(|st| {
        st.stopped.clear();
        st.persisted.clear();
    });
    n
}

/// Resume anything still recorded (used on every exit path, incl. panics).
pub fn emergency_resume() {
    let pending = with(|st| !st.stopped.is_empty());
    if pending {
        flush();
        recover();
    }
}

pub fn shutdown() {
    flush();
    with(|st| {
        st.lock = None;
        st.touched = false;
    });
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::proc::tests::{reap, spawn, wait_state};

    static SERIAL: Mutex<()> = Mutex::new(());

    pub struct Isolated {
        _dir: tempfile::TempDir,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    /// Serialize tests touching global state and point it at a temp dir.
    pub fn isolate() -> Isolated {
        let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("WAYSUSPEND_STATE_DIR", dir.path());
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Isolated {
            _dir: dir,
            _guard: guard,
        }
    }

    #[test]
    fn write_ahead_and_recover() {
        let _g = isolate();
        let a = spawn("exec sleep 30");
        let b = spawn("exec sleep 30");
        let (pa, pb) = (a.id() as i32, b.id() as i32);
        std::thread::sleep(Duration::from_millis(50));
        assert!(proc::signal_pid(pa, libc::SIGSTOP));
        assert!(proc::signal_pid(pb, libc::SIGSTOP));
        // Recorded synchronously, before any flush
        let path = dir().join("stopped");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("{pa} ")) && text.contains(&format!("{pb} ")));

        // Simulated crash; b's start time tampered to emulate PID reuse
        fs::write(&path, format!("{pa} {}\n{pb} 1\n", proc::starttime(pa))).unwrap();
        assert_eq!(recover(), 1);
        assert_eq!(wait_state(pa, 'S', 2000), Some('S'));
        assert_eq!(proc::state(pb), Some('T'));
        assert!(!path.exists());
        reap(a);
        reap(b);
    }

    #[test]
    fn single_instance_lock_and_probe_does_not_clobber() {
        let _g = isolate();
        assert!(lock());
        let path = dir().join("stopped");
        fs::write(&path, "123 456\n").unwrap();
        // A second instance can't take the lock ...
        let other = OpenOptions::new()
            .read(true)
            .open(dir().join("lock"))
            .unwrap();
        assert_ne!(
            unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        // The holder's PID is readable while the lock is held
        assert_eq!(running_pid(), Some(std::process::id() as i32));
        // ... and a lock-less instance that stopped nothing doesn't rewrite the state
        *STATE.lock().unwrap() = None;
        assert_eq!(running_pid(), None);
        flush();
        assert!(path.exists());
    }
}
