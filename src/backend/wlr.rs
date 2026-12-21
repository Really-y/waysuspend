//! Generic Wayland backend: wlr-foreign-toplevel-management-unstable-v1
//! (sway, labwc, river, wayfire, hikari, niri, Mir, COSMIC, ...).
//! The protocol has no PIDs, so processes are resolved heuristically from
//! app_id (proc::find_by_app_id). Prefer a compositor-specific backend.

#![cfg(feature = "wlr")]

use std::collections::HashMap;
use std::sync::mpsc;

use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1},
};

use super::{env_nonempty, protect_peer, Backend, BackendInfo, Event, Tx};
use crate::proc;
use crate::window::{Window, WindowId};

pub static INFO: BackendInfo = BackendInfo {
    name: "wlr",
    description: "generic Wayland via wlr-foreign-toplevel-management (heuristic PIDs)",
    detect: || env_nonempty("WAYLAND_DISPLAY").is_some(),
    start,
};

#[derive(Default)]
struct Toplevel {
    id: WindowId,
    title: Option<String>,
    app_id: Option<String>,
    parent: Option<ObjectId>,
    activated: bool,
    registered: bool,
    pid: i32,
    resolved_app: Option<String>,
}

struct St {
    tx: Tx,
    toplevels: HashMap<ObjectId, Toplevel>,
    next_id: WindowId,
    finished: bool,
    last_active: Option<WindowId>,
}

impl St {
    fn report_focus(&mut self) {
        // Deactivation of the old and activation of the new window arrive in
        // separate `done` batches; report the settled state after dispatching.
        let active = self
            .toplevels
            .values()
            .filter(|t| t.activated && t.registered)
            .map(|t| t.id)
            .last()
            .unwrap_or(0);
        if self.last_active != Some(active) {
            self.last_active = Some(active);
            let _ = self.tx.send(Event::Active(active));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for St {
    fn event(
        st: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            manager::Event::Toplevel { toplevel } => {
                let id = st.next_id;
                st.next_id += 1;
                st.toplevels.insert(
                    toplevel.id(),
                    Toplevel {
                        id,
                        ..Default::default()
                    },
                );
            }
            manager::Event::Finished => st.finished = true,
            _ => {}
        }
    }

    event_created_child!(St, ZwlrForeignToplevelManagerV1, [
        manager::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for St {
    fn event(
        st: &mut Self,
        h: &ZwlrForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let key = h.id();
        if let handle::Event::Closed = event {
            if let Some(top) = st.toplevels.remove(&key) {
                let _ = st.tx.send(Event::Remove(top.id));
            }
            h.destroy();
            return;
        }
        let parent_id = match &event {
            handle::Event::Done => st
                .toplevels
                .get(&key)
                .and_then(|t| t.parent.as_ref())
                .and_then(|p| st.toplevels.get(p))
                .map(|p| p.id),
            _ => None,
        };
        let Some(top) = st.toplevels.get_mut(&key) else {
            return;
        };
        match event {
            handle::Event::Title { title } => top.title = Some(title),
            handle::Event::AppId { app_id } => top.app_id = Some(app_id),
            handle::Event::State { state } => {
                top.activated = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_ne_bytes(*c))
                    .any(|s| s == handle::State::Activated as u32);
            }
            handle::Event::Parent { parent } => top.parent = parent.map(|p| p.id()),
            handle::Event::Done => {
                // (Re)resolve the PID when the app_id changes or the process went away
                if top.resolved_app != top.app_id || top.pid == 0 || proc::starttime(top.pid) == 0 {
                    top.pid = proc::find_by_app_id(top.app_id.as_deref().unwrap_or(""));
                    top.resolved_app = top.app_id.clone();
                    log::debug!(
                        "wlr: toplevel {:#x} app_id={:?} -> pid {}",
                        top.id,
                        top.app_id,
                        top.pid
                    );
                }
                let mut w =
                    Window::wayland(top.id, top.pid, top.app_id.as_deref(), top.title.as_deref());
                w.parent = parent_id.unwrap_or(0);
                w.pid_guessed = true;
                top.registered = true;
                let _ = st.tx.send(Event::Upsert(w));
            }
            _ => {}
        }
    }
}

struct Wlr;
impl Backend for Wlr {}

fn start(tx: Tx, _probe: bool) -> Result<Box<dyn Backend>, String> {
    let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("wlr".into())
        .spawn(move || {
            let setup = || -> Result<_, String> {
                let conn = Connection::connect_to_env()
                    .map_err(|e| format!("Cannot connect to Wayland display: {e}"))?;
                protect_peer(&conn.backend().poll_fd());
                let (globals, queue) =
                    registry_queue_init::<St>(&conn).map_err(|e| e.to_string())?;
                let qh = queue.handle();
                let mgr: ZwlrForeignToplevelManagerV1 =
                    globals.bind(&qh, 1..=3, ()).map_err(|_| {
                        "Compositor doesn't support zwlr_foreign_toplevel_manager_v1".to_string()
                    })?;
                Ok((conn, queue, mgr))
            };
            let (_conn, mut queue, _mgr) = match setup() {
                Ok(x) => x,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };
            let mut st = St {
                tx: tx.clone(),
                toplevels: HashMap::new(),
                next_id: 1,
                finished: false,
                last_active: None,
            };
            // Receive the initial toplevels and their state
            for _ in 0..2 {
                if let Err(e) = queue.roundtrip(&mut st) {
                    let _ = init_tx.send(Err(e.to_string()));
                    return;
                }
            }
            st.report_focus();
            let _ = init_tx.send(Ok(()));

            loop {
                if let Err(e) = queue.blocking_dispatch(&mut st) {
                    let _ = tx.send(Event::Lost("wlr", format!("Wayland connection lost ({e})")));
                    return;
                }
                if st.finished {
                    let _ = tx.send(Event::Lost(
                        "wlr",
                        "compositor stopped sending toplevel events".into(),
                    ));
                    return;
                }
                st.report_focus();
            }
        })
        .map_err(|e| e.to_string())?;
    init_rx
        .recv()
        .map_err(|_| "wlr backend thread died".to_string())??;
    Ok(Box::new(Wlr))
}
