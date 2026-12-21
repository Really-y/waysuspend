//! Power profile switching for game mode: power-profiles-daemon's
//! `ActiveProfile` over D-Bus (system bus), e.g. "performance" while a game
//! is focused, so the CPU and GPU run at full clocks.
//!
//! A connection is opened per call and closed again: nothing is kept that
//! could wake the daemon up while idle. Without the `dbus` feature,
//! `powerprofilesctl` is used if it is installed.

use std::sync::atomic::Ordering;

use crate::proc::DRY_RUN;

/// Switch the system power profile to `name` (e.g. "performance").
/// Returns the profile that was active before, to pass to [`restore`] when
/// game mode ends; None if switching is unavailable or failed (logged at
/// debug level), or the profile already was `name`.
pub fn set(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if DRY_RUN.load(Ordering::Relaxed) {
        log::info!("[dry-run] set power profile '{name}'");
        return None;
    }
    imp::set(name)
}

/// Switch back to a profile returned by [`set`].
pub fn restore(prev: &str) {
    let prev = prev.trim();
    if prev.is_empty() {
        return;
    }
    if DRY_RUN.load(Ordering::Relaxed) {
        log::info!("[dry-run] restore power profile '{prev}'");
        return;
    }
    imp::restore(prev);
}

#[cfg(feature = "dbus")]
mod imp {
    use std::collections::HashMap;

    use zbus::blocking::{proxy::Builder, Connection, Proxy};
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::OwnedValue;

    /// (bus name / interface, object path): current power-profiles-daemon
    /// first, then the pre-0.20 name, which newer versions still provide.
    const SERVICES: [(&str, &str); 2] = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
        ),
        ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
    ];

    fn proxy<'a>(conn: &Connection, (iface, path): (&'a str, &'a str)) -> zbus::Result<Proxy<'a>> {
        Builder::new(conn)
            .destination(iface)?
            .path(path)?
            .interface(iface)?
            .cache_properties(CacheProperties::No)
            .build()
    }

    /// Find the running service; returns its proxy and current profile.
    fn find(conn: &Connection) -> Option<(Proxy<'static>, String)> {
        for svc in SERVICES {
            match proxy(conn, svc).and_then(|p| {
                let active = p.get_property::<String>("ActiveProfile")?;
                Ok((p, active))
            }) {
                Ok(found) => return Some(found),
                Err(e) => log::debug!("Power profiles via {}: {e}", svc.0),
            }
        }
        None
    }

    /// Names in the `Profiles` property; None if it can't be read.
    fn available(p: &Proxy<'_>) -> Option<Vec<String>> {
        let profiles = p
            .get_property::<Vec<HashMap<String, OwnedValue>>>("Profiles")
            .ok()?;
        Some(
            profiles
                .iter()
                .filter_map(|m| m.get("Profile"))
                .filter_map(|v| <&str>::try_from(&**v).ok().map(str::to_owned))
                .collect(),
        )
    }

    /// Set `name` on `conn`; previous profile on success.
    pub(super) fn set_on(conn: &Connection, name: &str) -> Option<String> {
        let Some((p, prev)) = find(conn) else {
            log::debug!("power-profiles-daemon not available; not switching to '{name}'");
            return None;
        };
        if prev == name {
            log::debug!("Power profile already '{name}'");
            return None;
        }
        if let Some(list) = available(&p) {
            if !list.iter().any(|n| n == name) {
                log::warn!(
                    "Unknown power profile '{name}' (available: {}); not switching",
                    list.join(", ")
                );
                return None;
            }
        }
        match p.set_property("ActiveProfile", name) {
            Ok(()) => {
                log::info!("Power profile: {prev} -> {name}");
                Some(prev)
            }
            Err(e) => {
                log::warn!("Cannot set power profile '{name}': {e}");
                None
            }
        }
    }

    pub(super) fn restore_on(conn: &Connection, prev: &str) {
        let Some((p, current)) = find(conn) else {
            log::debug!("power-profiles-daemon not available; cannot restore '{prev}'");
            return;
        };
        if current == prev {
            return;
        }
        match p.set_property("ActiveProfile", prev) {
            Ok(()) => log::info!("Power profile: {current} -> {prev}"),
            Err(e) => log::warn!("Cannot restore power profile '{prev}': {e}"),
        }
    }

    fn system() -> Option<Connection> {
        Connection::system()
            .map_err(|e| log::debug!("No system bus for power profiles: {e}"))
            .ok()
    }

    pub(super) fn set(name: &str) -> Option<String> {
        set_on(&system()?, name)
    }

    pub(super) fn restore(prev: &str) {
        if let Some(conn) = system() {
            restore_on(&conn, prev);
        }
    }
}

#[cfg(not(feature = "dbus"))]
mod imp {
    use std::process::{Command, Stdio};

    fn ctl(args: &[&str]) -> Option<String> {
        let out = Command::new("powerprofilesctl")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| log::debug!("powerprofilesctl unavailable: {e}"))
            .ok()?;
        if !out.status.success() {
            log::debug!("powerprofilesctl {} failed: {}", args.join(" "), out.status);
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    pub(super) fn set(name: &str) -> Option<String> {
        let prev = ctl(&["get"])?;
        if prev == name {
            return None;
        }
        if ctl(&["set", name]).is_none() {
            log::warn!("Cannot set power profile '{name}'");
            return None;
        }
        log::info!("Power profile: {prev} -> {name}");
        Some(prev)
    }

    pub(super) fn restore(prev: &str) {
        if ctl(&["get"]).is_some_and(|cur| cur == prev) {
            return;
        }
        match ctl(&["set", prev]) {
            Some(_) => log::info!("Power profile restored to {prev}"),
            None => log::warn!("Cannot restore power profile '{prev}'"),
        }
    }
}

#[cfg(all(test, feature = "dbus"))]
mod tests {
    use std::collections::HashMap;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use zbus::blocking::{connection, Connection};
    use zbus::zvariant::{OwnedValue, Str};

    use super::imp::{restore_on, set_on};

    struct Ppd(Arc<Mutex<String>>);

    #[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
    impl Ppd {
        #[zbus(property)]
        fn active_profile(&self) -> String {
            self.0.lock().unwrap().clone()
        }
        #[zbus(property)]
        fn set_active_profile(&mut self, v: String) {
            *self.0.lock().unwrap() = v;
        }
        #[zbus(property)]
        fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
            ["power-saver", "balanced", "performance"]
                .iter()
                .map(|p| HashMap::from([("Profile".to_owned(), OwnedValue::from(Str::from(*p)))]))
                .collect()
        }
    }

    /// Private bus; killed on drop.
    struct Bus(i32, String);

    impl Drop for Bus {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGTERM) };
        }
    }

    fn bus() -> Option<Bus> {
        let out = Command::new("dbus-daemon")
            .args(["--session", "--fork", "--print-address=1", "--print-pid=1"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut it = text.split_whitespace();
        let addr = it.next()?.to_owned();
        Some(Bus(it.next()?.parse().ok()?, addr))
    }

    #[test]
    fn set_and_restore() {
        let Some(bus) = bus() else {
            eprintln!("dbus-daemon not installed; skipping");
            return;
        };
        let client = || {
            connection::Builder::address(bus.1.as_str())
                .unwrap()
                .build()
                .unwrap()
        };

        // No service on the bus: nothing to switch
        assert_eq!(set_on(&client(), "performance"), None);

        let active = Arc::new(Mutex::new("balanced".to_owned()));
        let _server: Connection = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .name("org.freedesktop.UPower.PowerProfiles")
            .unwrap()
            .serve_at("/org/freedesktop/UPower/PowerProfiles", Ppd(active.clone()))
            .unwrap()
            .build()
            .unwrap();

        let prev = set_on(&client(), "performance");
        assert_eq!(prev.as_deref(), Some("balanced"));
        assert_eq!(*active.lock().unwrap(), "performance");

        // Already there / unknown profile: no change, nothing to restore
        assert_eq!(set_on(&client(), "performance"), None);
        assert_eq!(set_on(&client(), "turbo"), None);
        assert_eq!(*active.lock().unwrap(), "performance");

        restore_on(&client(), &prev.unwrap());
        assert_eq!(*active.lock().unwrap(), "balanced");
    }
}
