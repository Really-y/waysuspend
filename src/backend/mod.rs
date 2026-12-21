//! Window-system backends. Each one runs on its own thread(s) and reports
//! windows, focus and failures to the core over a channel; the core owns
//! all state, so no locking is needed.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;

use crate::proc;
use crate::window::{Window, WindowId};

pub mod hyprland;
pub mod kwin;
pub mod niri;
pub mod sway;
pub mod wlr;
pub mod x11;

#[derive(Debug)]
pub enum Event {
    /// A window appeared or changed (full replacement).
    Upsert(Window),
    /// Title changed.
    Title(WindowId, String),
    Remove(WindowId),
    /// Focused toplevel; 0 for none.
    Active(WindowId),
    /// Connection to the window system lost: resume everything and exit.
    Lost(&'static str, String),
    /// On battery power?
    Power(bool),
    /// Termination signal, or SIGHUP (reload), received.
    Signal(i32),
    /// Nothing happened in the window system, but there is work to do.
    Wake,
}

pub type Tx = Sender<Event>;

/// A running backend.
pub trait Backend {
    /// Release compositor-side resources (e.g. KWin script).
    fn stop(&mut self) {}
}

pub struct BackendInfo {
    pub name: &'static str,
    pub description: &'static str,
    /// Does the environment look like this backend applies?
    pub detect: fn() -> bool,
    /// Connect; send the initial windows and focus as events; keep reporting.
    /// `probe` is set for one-shot runs (--list-windows) that must not
    /// disturb a running daemon.
    pub start: fn(tx: Tx, probe: bool) -> Result<Box<dyn Backend>, String>,
}

/// Compiled-in backends, in auto-detection order: compositor-specific ones
/// with exact PIDs first, then the generic Wayland protocol, then X11.
pub fn all() -> Vec<&'static BackendInfo> {
    #[allow(unused_mut)]
    let mut v = vec![&sway::INFO, &hyprland::INFO, &niri::INFO];
    #[cfg(feature = "dbus")]
    v.push(&kwin::INFO);
    #[cfg(feature = "wlr")]
    v.push(&wlr::INFO);
    #[cfg(feature = "x11")]
    v.push(&x11::INFO);
    v
}

/// Start the named backend, or auto-detect when `name` is None or "auto".
pub fn start(
    name: Option<&str>,
    tx: &Tx,
    probe: bool,
) -> Result<(&'static BackendInfo, Box<dyn Backend>), String> {
    let backends = all();
    if let Some(name) = name.filter(|n| *n != "auto") {
        let info = backends
            .into_iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("Unknown or not compiled-in backend '{name}'"))?;
        log::debug!("Trying backend '{}': {}", info.name, info.description);
        return (info.start)(tx.clone(), probe).map(|b| (info, b));
    }

    let mut reasons = String::new();
    for info in backends {
        if !(info.detect)() {
            continue;
        }
        log::debug!("Trying backend '{}': {}", info.name, info.description);
        match (info.start)(tx.clone(), probe) {
            Ok(b) => {
                if info.name == "x11" && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    log::warn!(
                        "Running on Wayland but only the X11 backend could start: \
                                only XWayland windows will be managed.{reasons}"
                    );
                }
                return Ok((info, b));
            }
            Err(e) => {
                log::debug!("Backend '{}' unavailable: {e}", info.name);
                reasons.push_str(&format!("\n  {}: {e}", info.name));
            }
        }
    }
    Err(format!(
        "No usable window-system backend found.{}{reasons}",
        if reasons.is_empty() {
            " (No Wayland or X11 session detected.)"
        } else {
            ""
        }
    ))
}

// ---- helpers shared by socket-based backends ----

/// Connect to a Unix socket and protect its peer (the compositor) from being stopped.
pub fn connect(path: &str) -> Result<UnixStream, String> {
    let stream = UnixStream::connect(path).map_err(|e| format!("Cannot connect to {path}: {e}"))?;
    protect_peer(&stream);
    Ok(stream)
}

pub fn protect_peer(fd: &impl std::os::fd::AsRawFd) -> i32 {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    } == 0;
    if ok && cred.pid > 0 {
        proc::protect(cred.pid);
        cred.pid
    } else {
        0
    }
}

pub fn read_to_end(mut stream: UnixStream) -> Result<String, String> {
    let mut s = String::new();
    stream
        .read_to_string(&mut s)
        .map_err(|e| format!("IPC read failed: {e}"))?;
    Ok(s)
}

pub fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

/// JSON accessors tolerant of missing / null members.
pub fn jstr<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

pub fn jint(v: &serde_json::Value, key: &str) -> i64 {
    v.get(key)
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

pub fn jbool(v: &serde_json::Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}
