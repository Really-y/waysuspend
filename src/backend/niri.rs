//! niri: JSON event stream on $NIRI_SOCKET (types as in the niri-ipc crate).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};

use serde_json::Value;

use super::{connect, env_nonempty, jbool, jint, jstr, Backend, BackendInfo, Event, Tx};
use crate::window::{Window, WindowId};

pub static INFO: BackendInfo = BackendInfo {
    name: "niri",
    description: "niri (JSON event stream over $NIRI_SOCKET)",
    detect: || env_nonempty("NIRI_SOCKET").is_some_and(|p| std::path::Path::new(&p).exists()),
    start,
};

fn window_of(w: &Value) -> Option<Window> {
    let id = jint(w, "id");
    (id > 0).then(|| {
        Window::wayland(
            id as u64,
            jint(w, "pid") as i32,
            jstr(w, "app_id"),
            jstr(w, "title"),
        )
    })
}

fn handle(ev: &Value, known: &mut HashSet<WindowId>, tx: &Tx) {
    if let Some(body) = ev.get("WindowsChanged") {
        // Full list: drop windows that are gone, update the rest
        let mut seen = HashSet::new();
        let mut focused = 0;
        for w in body
            .get("windows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(win) = window_of(w) {
                if jbool(w, "is_focused") {
                    focused = win.id;
                }
                seen.insert(win.id);
                let _ = tx.send(Event::Upsert(win));
            }
        }
        for gone in known.difference(&seen) {
            let _ = tx.send(Event::Remove(*gone));
        }
        *known = seen;
        let _ = tx.send(Event::Active(focused));
    } else if let Some(body) = ev.get("WindowOpenedOrChanged") {
        if let Some(w) = body.get("window") {
            if let Some(win) = window_of(w) {
                let id = win.id;
                known.insert(id);
                let _ = tx.send(Event::Upsert(win));
                if jbool(w, "is_focused") {
                    let _ = tx.send(Event::Active(id));
                }
            }
        }
    } else if let Some(body) = ev.get("WindowClosed") {
        let id = jint(body, "id") as u64;
        known.remove(&id);
        let _ = tx.send(Event::Remove(id));
    } else if let Some(body) = ev.get("WindowFocusChanged") {
        // {"id": N} or {"id": null}
        let _ = tx.send(Event::Active(jint(body, "id") as u64));
    }
}

struct Niri;
impl Backend for Niri {}

fn start(tx: Tx, _probe: bool) -> Result<Box<dyn Backend>, String> {
    let path = env_nonempty("NIRI_SOCKET").ok_or("NIRI_SOCKET is not set")?;
    let mut stream = connect(&path)?;
    stream
        .write_all(b"\"EventStream\"\n")
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply).map_err(|e| e.to_string())?;
    if !reply.contains("\"Ok\"") {
        return Err(format!("niri refused event stream: {}", reply.trim()));
    }

    // niri sends the full state (WindowsChanged, ...) first; apply it before returning
    let mut known = HashSet::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("niri closed the event stream".into());
        }
        let ev: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let initial = ev.get("WindowsChanged").is_some();
        handle(&ev, &mut known, &tx);
        if initial {
            break;
        }
    }

    std::thread::Builder::new()
        .name("niri".into())
        .spawn(move || {
            for line in reader.lines() {
                match line {
                    Ok(l) => handle(
                        &serde_json::from_str(&l).unwrap_or(Value::Null),
                        &mut known,
                        &tx,
                    ),
                    Err(_) => break,
                }
            }
            let _ = tx.send(Event::Lost("niri", "event stream closed".into()));
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(Niri))
}
