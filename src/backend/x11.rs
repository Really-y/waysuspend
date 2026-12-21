//! X11 (and XWayland) via EWMH with x11rb: _NET_CLIENT_LIST, _NET_ACTIVE_WINDOW,
//! _NET_WM_PID, WM_CLASS, _NET_WM_NAME. No GTK / libwnck needed.

#![cfg(feature = "x11")]

use std::collections::HashSet;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, Window as XWindow,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

use super::{env_nonempty, Backend, BackendInfo, Event, Tx};
use crate::window::Window;

pub static INFO: BackendInfo = BackendInfo {
    name: "x11",
    description: "X11 / XWayland via EWMH (x11rb)",
    detect: || env_nonempty("DISPLAY").is_some(),
    start,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_ACTIVE_WINDOW,
        _NET_WM_PID,
        _NET_WM_NAME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        UTF8_STRING,
    }
}

struct X {
    conn: RustConnection,
    root: XWindow,
    atoms: Atoms,
    hostname: String,
}

/// Is WM_CLIENT_MACHINE this host? Either name may be fully qualified.
fn same_host(client: &str, host: &str) -> bool {
    let short = |s: &str| s.split('.').next().unwrap_or("").to_ascii_lowercase();
    let client = client.trim_end_matches('\0');
    client.is_empty() || client == "localhost" || host.is_empty() || short(client) == short(host)
}

type XResult<T> = Result<T, Box<dyn std::error::Error>>;

impl X {
    fn prop32(&self, win: XWindow, prop: u32, ty: impl Into<u32>) -> XResult<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, win, prop, ty, 0, 4096)?
            .reply()?;
        Ok(reply.value32().map(|v| v.collect()).unwrap_or_default())
    }

    fn prop_bytes(
        &self,
        win: XWindow,
        prop: impl Into<u32>,
        ty: impl Into<u32>,
    ) -> XResult<Vec<u8>> {
        Ok(self
            .conn
            .get_property(false, win, prop, ty, 0, 4096)?
            .reply()?
            .value)
    }

    fn client_list(&self) -> XResult<Vec<XWindow>> {
        self.prop32(self.root, self.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)
    }

    fn active(&self) -> u64 {
        self.prop32(self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW)
            .ok()
            .and_then(|v| v.first().copied())
            .unwrap_or(0) as u64
    }

    fn window(&self, win: XWindow) -> XResult<Window> {
        let mut w = Window::new(win as u64);
        w.pid = self
            .prop32(win, self.atoms._NET_WM_PID, AtomEnum::CARDINAL)?
            .first()
            .copied()
            .unwrap_or(0) as i32;
        // A remote client's PID (ssh -X) would name an unrelated local process
        let machine = self.prop_bytes(win, AtomEnum::WM_CLIENT_MACHINE, AtomEnum::ANY)?;
        if !same_host(&String::from_utf8_lossy(&machine), &self.hostname) {
            w.pid = 0;
        }

        let name = self.prop_bytes(win, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)?;
        let name = if name.is_empty() {
            self.prop_bytes(win, AtomEnum::WM_NAME, AtomEnum::ANY)?
        } else {
            name
        };
        w.title = Some(String::from_utf8_lossy(&name).into_owned());

        let class = self.prop_bytes(win, AtomEnum::WM_CLASS, AtomEnum::STRING)?;
        let mut parts = class
            .split(|&b| b == 0)
            .map(|p| String::from_utf8_lossy(p).into_owned());
        w.wm_class = parts.next().filter(|s| !s.is_empty());
        w.wm_class_group = parts.next().filter(|s| !s.is_empty());
        w.app_id = w.wm_class_group.clone();

        let transient = self.prop32(win, AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW)?;
        w.parent = transient.first().copied().unwrap_or(0) as u64;
        if w.parent == win as u64 {
            w.parent = 0;
        }

        // Same notion of "main window" as libwnck: normal or dialog toplevels
        let types = self.prop32(win, self.atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM)?;
        w.is_normal = types.is_empty()
            || types.iter().any(|&t| {
                t == self.atoms._NET_WM_WINDOW_TYPE_NORMAL
                    || t == self.atoms._NET_WM_WINDOW_TYPE_DIALOG
            });
        Ok(w)
    }

    fn watch(&self, win: XWindow) {
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let _ = self.conn.change_window_attributes(win, &aux);
    }

    fn report(&self, win: XWindow, tx: &Tx) {
        if let Ok(w) = self.window(win) {
            let _ = tx.send(Event::Upsert(w));
        }
    }
}

struct X11;
impl Backend for X11 {}

fn start(tx: Tx, _probe: bool) -> Result<Box<dyn Backend>, String> {
    let (conn, screen) = x11rb::connect(None).map_err(|e| {
        format!(
            "Cannot open X11 display '{}': {e}",
            env_nonempty("DISPLAY").unwrap_or_default()
        )
    })?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let x = X {
        conn,
        root,
        atoms,
        hostname: hostname.trim().to_owned(),
    };
    x.watch(root);

    let mut known: HashSet<XWindow> = x
        .client_list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    for &win in &known {
        x.watch(win);
        x.report(win, &tx);
    }
    let _ = tx.send(Event::Active(x.active()));
    x.conn.flush().map_err(|e| e.to_string())?;

    std::thread::Builder::new()
        .name("x11".into())
        .spawn(move || loop {
            let event = match x.conn.wait_for_event() {
                Ok(ev) => ev,
                Err(e) => {
                    let _ = tx.send(Event::Lost(
                        "x11",
                        format!("X server connection broken ({e})"),
                    ));
                    return;
                }
            };
            let XEvent::PropertyNotify(ev) = event else {
                continue;
            };
            if ev.window == x.root && ev.atom == x.atoms._NET_CLIENT_LIST {
                let now: HashSet<XWindow> =
                    x.client_list().unwrap_or_default().into_iter().collect();
                for &win in now.difference(&known) {
                    x.watch(win);
                    x.report(win, &tx);
                }
                for &win in known.difference(&now) {
                    let _ = tx.send(Event::Remove(win as u64));
                }
                known = now;
            } else if ev.window == x.root && ev.atom == x.atoms._NET_ACTIVE_WINDOW {
                let active = x.active();
                if active != 0 {
                    x.report(active as XWindow, &tx);
                }
                let _ = tx.send(Event::Active(active));
            } else if ev.window != x.root
                && known.contains(&ev.window)
                && [
                    x.atoms._NET_WM_NAME,
                    AtomEnum::WM_NAME.into(),
                    AtomEnum::WM_CLASS.into(),
                ]
                .contains(&ev.atom)
            {
                x.report(ev.window, &tx);
            }
            let _ = x.conn.flush();
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(X11))
}

#[cfg(test)]
mod tests {
    use super::same_host;

    #[test]
    fn remote_clients() {
        assert!(same_host("laptop", "laptop"));
        assert!(same_host("Laptop.example.org\0", "laptop"));
        assert!(same_host("", "laptop")); // Property not set
        assert!(!same_host("server", "laptop"));
        assert!(!same_host("server.example.org", "laptop.example.org"));
    }
}
