//! Hyprland: events from .socket2.sock, window list (with PIDs) from
//! `j/clients` on .socket.sock. Formats follow Hyprland's src/ipc.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use serde_json::Value;

use super::{connect, env_nonempty, jint, jstr, read_to_end, Backend, BackendInfo, Event, Tx};
use crate::window::{Window, WindowId};

pub static INFO: BackendInfo = BackendInfo {
    name: "hyprland",
    description: "Hyprland (event socket2 + j/clients)",
    detect: || socket_dir().is_some(),
    start,
};

fn socket_dir() -> Option<PathBuf> {
    let sig = env_nonempty("HYPRLAND_INSTANCE_SIGNATURE")?;
    // Hyprland >= 0.40: $XDG_RUNTIME_DIR/hypr; older: /tmp/hypr
    let runtime = env_nonempty("XDG_RUNTIME_DIR").unwrap_or_default();
    [
        PathBuf::from(runtime).join("hypr").join(&sig),
        PathBuf::from("/tmp/hypr").join(&sig),
    ]
    .into_iter()
    .find(|d| d.join(".socket2.sock").exists())
}

fn request(dir: &std::path::Path, command: &str) -> Result<String, String> {
    let mut s = connect(&dir.join(".socket.sock").to_string_lossy())?;
    s.write_all(command.as_bytes()).map_err(|e| e.to_string())?;
    read_to_end(s)
}

fn parse_address(s: &str) -> WindowId {
    u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).unwrap_or(0)
}

fn window_of(client: &Value) -> Option<Window> {
    let id = parse_address(jstr(client, "address")?);
    if id == 0 {
        return None;
    }
    let class = jstr(client, "class")
        .filter(|c| !c.is_empty())
        .or(jstr(client, "initialClass"));
    Some(Window::wayland(
        id,
        jint(client, "pid") as i32,
        class,
        jstr(client, "title"),
    ))
}

struct Sync {
    dir: PathBuf,
    known: HashSet<WindowId>,
    /// Hyprland sends both windowtitle and windowtitlev2 (>= 0.38); once v2
    /// has been seen, the legacy event needn't trigger a full re-query.
    title_v2: bool,
}

impl Sync {
    /// Re-read the full client list
    fn refresh(&mut self, tx: &Tx) -> Result<(), String> {
        let reply = request(&self.dir, "j/clients")?;
        let clients: Value = serde_json::from_str(&reply).map_err(|e| e.to_string())?;
        let clients = clients.as_array().ok_or("Unexpected j/clients reply")?;
        for w in clients.iter().filter_map(window_of) {
            self.known.insert(w.id);
            let _ = tx.send(Event::Upsert(w));
        }
        Ok(())
    }

    fn ensure_known(&mut self, id: WindowId, tx: &Tx) {
        if id != 0 && !self.known.contains(&id) {
            if let Err(e) = self.refresh(tx) {
                log::debug!("hyprland: cannot refresh clients: {e}");
            }
        }
    }

    fn handle(&mut self, line: &str, tx: &Tx) {
        let Some((name, data)) = line.split_once(">>") else {
            return;
        };
        match name {
            "activewindowv2" => {
                let id = parse_address(data);
                self.ensure_known(id, tx);
                let _ = tx.send(Event::Active(id));
            }
            // openwindow>>ADDRESS,WORKSPACE,CLASS,TITLE (no PID): query clients
            "openwindow" => self.ensure_known(parse_address(data.split(',').next().unwrap()), tx),
            "closewindow" => {
                let id = parse_address(data);
                self.known.remove(&id);
                let _ = tx.send(Event::Remove(id));
            }
            "windowtitlev2" => {
                self.title_v2 = true;
                if let Some((addr, title)) = data.split_once(',') {
                    let _ = tx.send(Event::Title(parse_address(addr), title.to_owned()));
                }
            }
            "windowtitle" if !self.title_v2 => {
                let _ = self.refresh(tx);
            }
            _ => {}
        }
    }
}

struct Hyprland;
impl Backend for Hyprland {}

fn start(tx: Tx, _probe: bool) -> Result<Box<dyn Backend>, String> {
    let dir =
        socket_dir().ok_or("Hyprland socket not found (HYPRLAND_INSTANCE_SIGNATURE unset?)")?;
    // Subscribe first so no event is lost between listing and listening
    let events = connect(&dir.join(".socket2.sock").to_string_lossy())?;
    let mut sync = Sync {
        dir: dir.clone(),
        known: HashSet::new(),
        title_v2: false,
    };
    sync.refresh(&tx)?;
    let active = request(&dir, "j/activewindow")
        .ok()
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .and_then(|v| jstr(&v, "address").map(parse_address))
        .unwrap_or(0);
    let _ = tx.send(Event::Active(active));

    std::thread::Builder::new()
        .name("hyprland".into())
        .spawn(move || {
            for line in BufReader::new(events).lines() {
                match line {
                    Ok(line) => sync.handle(&line, &tx),
                    Err(_) => break,
                }
            }
            let _ = tx.send(Event::Lost("hyprland", "event socket closed".into()));
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(Hyprland))
}

#[cfg(test)]
mod tests {
    #[test]
    fn addresses() {
        // JSON uses "0x…", events use bare hex (Hyprland: std::format("{:x}", ptr))
        assert_eq!(super::parse_address("0x55d0f3a2b8c0"), 0x55d0f3a2b8c0);
        assert_eq!(super::parse_address("55d0f3a2b8c0"), 0x55d0f3a2b8c0);
        assert_eq!(super::parse_address(""), 0);
    }
}
