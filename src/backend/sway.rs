//! sway: i3-ipc over $SWAYSOCK. Reports PIDs, app_id and (XWayland) WM_CLASS.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use serde_json::Value;

use super::{connect, env_nonempty, jbool, jint, jstr, Backend, BackendInfo, Event, Tx};
use crate::window::Window;

pub static INFO: BackendInfo = BackendInfo {
    name: "sway",
    description: "sway (i3-ipc over $SWAYSOCK)",
    detect: || env_nonempty("SWAYSOCK").is_some_and(|p| std::path::Path::new(&p).exists()),
    start,
};

const MAGIC: &[u8; 6] = b"i3-ipc";
const SUBSCRIBE: u32 = 2;
const GET_TREE: u32 = 4;
const EVENT_WORKSPACE: u32 = 0x8000_0000;
const EVENT_WINDOW: u32 = 0x8000_0003;
const EVENT_SHUTDOWN: u32 = 0x8000_0006;

fn send(stream: &mut UnixStream, kind: u32, payload: &str) -> std::io::Result<()> {
    let mut msg = Vec::with_capacity(14 + payload.len());
    msg.extend_from_slice(MAGIC);
    msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    msg.extend_from_slice(&kind.to_ne_bytes());
    msg.extend_from_slice(payload.as_bytes());
    stream.write_all(&msg)
}

fn recv(stream: &mut UnixStream) -> std::io::Result<(u32, Value)> {
    let mut header = [0u8; 14];
    stream.read_exact(&mut header)?;
    if &header[..6] != MAGIC {
        return Err(std::io::Error::other("bad i3-ipc magic"));
    }
    let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
    let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok((
        kind,
        serde_json::from_slice(&payload).unwrap_or(Value::Null),
    ))
}

/// A sway container that is a view (has a pid) -> Window
fn window_of(node: &Value) -> Option<Window> {
    let id = jint(node, "id");
    node.get("pid")?;
    if id <= 0 {
        return None;
    }
    let app_id = jstr(node, "app_id");
    let mut w = Window::wayland(
        id as u64,
        jint(node, "pid") as i32,
        app_id,
        jstr(node, "name"),
    );
    if let Some(props) = node.get("window_properties").filter(|p| p.is_object()) {
        // XWayland window
        w.wm_class = jstr(props, "instance").map(Into::into);
        w.wm_class_group = jstr(props, "class").map(Into::into);
        w.app_id = app_id.or(jstr(props, "class")).map(Into::into);
    }
    Some(w)
}

fn walk(node: &Value, tx: &Tx, focused: &mut u64) {
    let kind = jstr(node, "type");
    if node.get("pid").is_some() && matches!(kind, Some("con") | Some("floating_con")) {
        if let Some(w) = window_of(node) {
            if jbool(node, "focused") {
                *focused = w.id;
            }
            let _ = tx.send(Event::Upsert(w));
        }
    }
    for key in ["nodes", "floating_nodes"] {
        for child in node
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            walk(child, tx, focused);
        }
    }
}

fn handle(kind: u32, ev: &Value, tx: &Tx) -> bool {
    match kind {
        EVENT_WINDOW => {
            let (Some(change), Some(c)) = (jstr(ev, "change"), ev.get("container")) else {
                return true;
            };
            if change == "close" {
                let _ = tx.send(Event::Remove(jint(c, "id") as u64));
            } else if let Some(w) = window_of(c) {
                let id = w.id;
                let _ = tx.send(Event::Upsert(w));
                if change == "focus" {
                    let _ = tx.send(Event::Active(id));
                }
            }
        }
        EVENT_WORKSPACE => {
            // Focusing an empty workspace leaves nothing focused; sway sends no
            // window event for that.
            if jstr(ev, "change") == Some("focus") {
                if let Some(cur) = ev.get("current") {
                    let empty = |k| {
                        cur.get(k)
                            .and_then(Value::as_array)
                            .is_none_or(|a| a.is_empty())
                    };
                    if empty("nodes") && empty("floating_nodes") {
                        let _ = tx.send(Event::Active(0));
                    }
                }
            }
        }
        EVENT_SHUTDOWN => {
            let _ = tx.send(Event::Lost("sway", "compositor is shutting down".into()));
            return false;
        }
        _ => {}
    }
    true
}

struct Sway;
impl Backend for Sway {}

fn start(tx: Tx, _probe: bool) -> Result<Box<dyn Backend>, String> {
    let path = env_nonempty("SWAYSOCK").ok_or("SWAYSOCK is not set")?;

    // Subscribe first, so nothing is lost between listing and listening
    let mut events = connect(&path)?;
    send(
        &mut events,
        SUBSCRIBE,
        r#"["window","workspace","shutdown"]"#,
    )
    .map_err(|e| e.to_string())?;
    let (_, reply) = recv(&mut events).map_err(|e| e.to_string())?;
    if !jbool(&reply, "success") {
        return Err(format!("sway refused event subscription: {reply}"));
    }

    let mut cmd = connect(&path)?;
    send(&mut cmd, GET_TREE, "").map_err(|e| e.to_string())?;
    let (_, tree) = recv(&mut cmd).map_err(|e| e.to_string())?;
    let mut focused = 0;
    walk(&tree, &tx, &mut focused);
    let _ = tx.send(Event::Active(focused));

    std::thread::Builder::new()
        .name("sway".into())
        .spawn(move || loop {
            match recv(&mut events) {
                Ok((kind, ev)) => {
                    if !handle(kind, &ev, &tx) {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Event::Lost("sway", format!("IPC connection closed ({e})")));
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(Sway))
}
