//! KDE Plasma (KWin 5.27 / 6). KWin doesn't expose window PIDs to ordinary
//! Wayland clients, so we load a tiny KWin script over D-Bus that reports
//! windows, captions and activation (with PIDs) back to us via callDBus().

#![cfg(feature = "dbus")]

use std::collections::HashMap;
use std::sync::Mutex;

use zbus::blocking::{fdo::DBusProxy, Connection};
use zbus::message::Header;
use zbus::names::BusName;

use super::{env_nonempty, Backend, BackendInfo, Event, Tx};
use crate::proc;
use crate::window::{Window, WindowId};

pub static INFO: BackendInfo = BackendInfo {
    name: "kwin",
    description: "KDE Plasma / KWin (KWin script + D-Bus)",
    detect: || {
        env_nonempty("XDG_CURRENT_DESKTOP").is_some_and(|d| d.contains("KDE"))
            || env_nonempty("KDE_FULL_SESSION").is_some()
    },
    start,
};

const KWIN: &str = "org.kde.KWin";
const OUR_PATH: &str = "/org/waysuspend/KWin";

fn script(bus_name: &str) -> String {
    format!(
        r#"var S = '{bus_name}', P = '{OUR_PATH}', I = 'org.waysuspend.KWin';
function wid(w) {{ return w ? String(w.internalId) : ''; }}
function report(w) {{
  if (!w) return;
  callDBus(S, P, I, 'Window', wid(w), String(w.pid || 0),
           String(w.resourceClass || ''), String(w.resourceName || ''),
           String(w.caption || ''), String(!!(w.normalWindow || w.dialog)),
           w.transientFor ? wid(w.transientFor) : '');
}}
function track(w) {{
  if (!w) return;
  report(w);
  if (w.captionChanged) w.captionChanged.connect(function () {{ report(w); }});
}}
var list = workspace.windowList ? workspace.windowList() : workspace.clientList();
for (var i = 0; i < list.length; ++i) track(list[i]);
(workspace.windowAdded || workspace.clientAdded).connect(track);
(workspace.windowRemoved || workspace.clientRemoved).connect(function (w) {{
  callDBus(S, P, I, 'Removed', wid(w));
}});
(workspace.windowActivated || workspace.clientActivated).connect(function (w) {{
  if (w) report(w);
  callDBus(S, P, I, 'Activated', wid(w));
}});
var a = workspace.activeWindow !== undefined ? workspace.activeWindow : workspace.activeClient;
callDBus(S, P, I, 'Activated', wid(a));
"#
    )
}

struct Ids {
    map: HashMap<String, WindowId>,
    next: WindowId,
}

impl Ids {
    fn get(&mut self, uuid: &str, create: bool) -> WindowId {
        if uuid.is_empty() {
            return 0;
        }
        if let Some(&id) = self.map.get(uuid) {
            return id;
        }
        if !create {
            return 0;
        }
        self.next += 1;
        self.map.insert(uuid.to_owned(), self.next);
        self.next
    }
}

struct Receiver {
    tx: Mutex<Tx>,
    kwin_owner: String,
    ids: Mutex<Ids>,
}

impl Receiver {
    fn check(&self, hdr: &Header<'_>) -> zbus::fdo::Result<()> {
        // Only KWin itself may feed us window information
        match hdr.sender() {
            Some(s) if s.as_str() == self.kwin_owner => Ok(()),
            _ => Err(zbus::fdo::Error::AccessDenied(
                "Only KWin may call this".into(),
            )),
        }
    }

    fn send(&self, ev: Event) {
        let _ = self.tx.lock().unwrap().send(ev);
    }
}

// Handle calls strictly in order: 'Window' must precede its 'Activated'
#[zbus::interface(name = "org.waysuspend.KWin", spawn = false)]
impl Receiver {
    #[allow(clippy::too_many_arguments)]
    fn window(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        id: String,
        pid: String,
        resource_class: String,
        resource_name: String,
        caption: String,
        normal: String,
        parent: String,
    ) -> zbus::fdo::Result<()> {
        self.check(&hdr)?;
        let (wid, parent) = {
            let mut ids = self.ids.lock().unwrap();
            (ids.get(&id, true), ids.get(&parent, false))
        };
        if wid != 0 {
            let mut w = Window::new(wid);
            w.pid = pid.parse().unwrap_or(0);
            w.is_normal = normal == "true";
            w.parent = parent;
            w.title = Some(caption);
            // resourceName ~ WM_CLASS instance, resourceClass ~ WM_CLASS class / app_id
            w.wm_class = Some(if resource_name.is_empty() {
                resource_class.clone()
            } else {
                resource_name
            });
            w.wm_class_group = Some(resource_class.clone());
            w.app_id = Some(resource_class);
            self.send(Event::Upsert(w));
        }
        Ok(())
    }

    fn removed(&self, #[zbus(header)] hdr: Header<'_>, id: String) -> zbus::fdo::Result<()> {
        self.check(&hdr)?;
        let wid = {
            let mut ids = self.ids.lock().unwrap();
            let wid = ids.get(&id, false);
            ids.map.remove(&id);
            wid
        };
        if wid != 0 {
            self.send(Event::Remove(wid));
        }
        Ok(())
    }

    fn activated(&self, #[zbus(header)] hdr: Header<'_>, id: String) -> zbus::fdo::Result<()> {
        self.check(&hdr)?;
        let wid = self.ids.lock().unwrap().get(&id, false);
        self.send(Event::Active(wid));
        Ok(())
    }
}

struct KWin {
    conn: Connection,
    plugin: String,
    script_path: std::path::PathBuf,
}

fn kwin_call<B>(
    conn: &Connection,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<zbus::Message>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(Some(KWIN), path, Some(iface), method, body)
}

impl Backend for KWin {
    fn stop(&mut self) {
        let _ = kwin_call(
            &self.conn,
            "/Scripting",
            "org.kde.kwin.Scripting",
            "unloadScript",
            &(self.plugin.as_str(),),
        );
        let _ = std::fs::remove_file(&self.script_path);
    }
}

fn start(tx: Tx, probe: bool) -> Result<Box<dyn Backend>, String> {
    let conn = Connection::session().map_err(|e| e.to_string())?;
    let dbus = DBusProxy::new(&conn).map_err(|e| e.to_string())?;
    let kwin_name = BusName::try_from(KWIN).unwrap();
    let owner = dbus
        .get_name_owner(kwin_name.clone())
        .map_err(|_| "KWin is not running on the session bus".to_string())?
        .to_string();

    // Never stop KWin itself
    if let Ok(pid) = dbus.get_connection_unix_process_id(BusName::try_from(owner.as_str()).unwrap())
    {
        proc::protect(pid as i32);
    }

    let receiver = Receiver {
        tx: Mutex::new(tx.clone()),
        kwin_owner: owner,
        ids: Mutex::new(Ids {
            map: HashMap::new(),
            next: 0,
        }),
    };
    conn.object_server()
        .at(OUR_PATH, receiver)
        .map_err(|e| e.to_string())?;

    // KWin leaving the bus means the session is over (or KWin crashed)
    let watch_conn = conn.clone();
    let watch_tx = tx.clone();
    std::thread::Builder::new()
        .name("kwin-watch".into())
        .spawn(move || {
            let Ok(proxy) = DBusProxy::new(&watch_conn) else {
                return;
            };
            let Ok(signals) = proxy.receive_name_owner_changed() else {
                return;
            };
            for sig in signals {
                if let Ok(args) = sig.args() {
                    if args.name().as_str() == KWIN && args.new_owner().is_none() {
                        let _ =
                            watch_tx.send(Event::Lost("kwin", "KWin left the session bus".into()));
                        return;
                    }
                }
            }
        })
        .map_err(|e| e.to_string())?;

    // A one-shot --list-windows run must not replace the daemon's script
    let plugin = if probe {
        format!("waysuspend-probe-{}", std::process::id())
    } else {
        "waysuspend".into()
    };
    let dir = crate::state::dir();
    let _ = std::fs::create_dir_all(&dir);
    let script_path = dir.join(format!("{plugin}.js"));
    let unique = conn
        .unique_name()
        .map(|n| n.to_string())
        .unwrap_or_default();
    std::fs::write(&script_path, script(&unique)).map_err(|e| e.to_string())?;

    let backend = KWin {
        conn: conn.clone(),
        plugin: plugin.clone(),
        script_path: script_path.clone(),
    };
    let path_str = script_path.to_string_lossy().into_owned();
    // Replace any stale instance from a previous run, then load and run ours
    let _ = kwin_call(
        &conn,
        "/Scripting",
        "org.kde.kwin.Scripting",
        "unloadScript",
        &(plugin.as_str(),),
    );
    let reply = kwin_call(
        &conn,
        "/Scripting",
        "org.kde.kwin.Scripting",
        "loadScript",
        &(path_str.as_str(), plugin.as_str()),
    )
    .map_err(|e| format!("KWin refused to load script: {e}"))?;
    let id: i32 = reply.body().deserialize().map_err(|e| e.to_string())?;
    if id < 0 {
        return Err(format!("KWin refused to load script {path_str}"));
    }
    // KWin 5.27/6: /Scripting/Script<N>; older: /<N>; fall back to Scripting.start()
    let ran = kwin_call(
        &conn,
        &format!("/Scripting/Script{id}"),
        "org.kde.kwin.Script",
        "run",
        &(),
    )
    .or_else(|_| kwin_call(&conn, &format!("/{id}"), "org.kde.kwin.Script", "run", &()))
    .or_else(|_| kwin_call(&conn, "/Scripting", "org.kde.kwin.Scripting", "start", &()));
    if let Err(e) = ran {
        let mut b = backend;
        b.stop();
        return Err(format!("Cannot run KWin script: {e}"));
    }
    log::debug!("kwin: script {id} loaded from {path_str}");
    Ok(Box::new(backend))
}
