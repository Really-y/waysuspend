//! Power profile switching for game mode: power-profiles-daemon over D-Bus
//! (system bus), e.g. "performance" while a game is focused, so the CPU and
//! GPU run at full clocks.
//!
//! "performance" and "power-saver" are *held* (`HoldProfile`): the daemon
//! drops a hold by itself when its holder's bus connection goes away, so a
//! crashed or killed waysuspend can't leave the system stuck in performance
//! mode. That connection stays open only while the hold lasts; when idle it
//! causes no wake-ups. Other profiles, or a daemon without `HoldProfile`
//! (older power-profiles-daemon), fall back to setting `ActiveProfile` with
//! a connection per call. Without the `dbus` feature, `powerprofilesctl` is
//! used if it is installed (no hold: a crash leaves the profile changed).

use std::sync::atomic::Ordering;

use crate::proc::DRY_RUN;

/// Switch the system power profile to `name` (e.g. "performance").
/// Returns the profile that was active before, to pass to [`restore`] when
/// game mode ends; None if switching is unavailable or failed (logged), or
/// the profile already was `name`. A hold from an earlier call is released
/// first.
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

/// End what [`set`] did: release the hold if there is one (the daemon then
/// goes back to the profile from before it), else switch back to `prev`.
pub fn restore(prev: &str) {
    let prev = prev.trim();
    if DRY_RUN.load(Ordering::Relaxed) {
        log::info!("[dry-run] restore power profile '{prev}'");
        return;
    }
    imp::restore(prev);
}

#[cfg(feature = "dbus")]
mod imp {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use zbus::blocking::{proxy::Builder, Connection, Proxy};
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::OwnedValue;

    type Service = (&'static str, &'static str);

    /// (bus name / interface, object path): current power-profiles-daemon
    /// first, then the pre-0.20 name, which newer versions still provide.
    const SERVICES: [Service; 2] = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
        ),
        ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
    ];

    /// Profiles power-profiles-daemon accepts in HoldProfile.
    const HOLDABLE: [&str; 2] = ["performance", "power-saver"];

    /// An active hold: released when the connection closes, whatever happens.
    struct Hold {
        conn: Connection,
        service: Service,
        cookie: u32,
        profile: String,
    }

    static HOLD: Mutex<Option<Hold>> = Mutex::new(None);

    fn take_hold() -> Option<Hold> {
        HOLD.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn proxy<'a>(conn: &Connection, (iface, path): Service) -> zbus::Result<Proxy<'a>> {
        Builder::new(conn)
            .destination(iface)?
            .path(path)?
            .interface(iface)?
            .cache_properties(CacheProperties::No)
            .build()
    }

    /// Find the running service; returns it, its proxy and current profile.
    fn find(conn: &Connection) -> Option<(Service, Proxy<'static>, String)> {
        for svc in SERVICES {
            match proxy(conn, svc).and_then(|p| {
                let active = p.get_property::<String>("ActiveProfile")?;
                Ok((svc, p, active))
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

    fn release(hold: Hold) {
        let res = proxy(&hold.conn, hold.service)
            .and_then(|p| p.call::<_, _, ()>("ReleaseProfile", &(hold.cookie,)));
        match res {
            Ok(()) => log::info!("Power profile: released hold on '{}'", hold.profile),
            // Closing the connection (dropping `hold`) releases it anyway
            Err(e) => log::debug!("ReleaseProfile({}): {e}", hold.cookie),
        }
    }

    /// Switch to `name` using `conn`, which is kept while a hold lasts.
    /// Previous profile on success.
    pub(super) fn set_on(conn: Connection, name: &str) -> Option<String> {
        if let Some(old) = take_hold() {
            release(old);
        }
        let Some((svc, p, prev)) = find(&conn) else {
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
        if HOLDABLE.contains(&name) {
            match p.call::<_, _, u32>("HoldProfile", &(name, "Game mode", "waysuspend")) {
                Ok(cookie) => {
                    log::info!("Power profile: {prev} -> {name} (held)");
                    drop(p);
                    *HOLD.lock().unwrap_or_else(|e| e.into_inner()) = Some(Hold {
                        conn,
                        service: svc,
                        cookie,
                        profile: name.to_owned(),
                    });
                    return Some(prev);
                }
                Err(e) => log::debug!("HoldProfile('{name}') unavailable ({e}); setting it"),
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

    /// Release the hold, if any; else switch back to `prev` using `connect`.
    pub(super) fn restore_with(connect: impl FnOnce() -> Option<Connection>, prev: &str) {
        if let Some(hold) = take_hold() {
            release(hold);
            return;
        }
        if prev.is_empty() {
            return;
        }
        let Some(conn) = connect() else { return };
        let Some((_, p, current)) = find(&conn) else {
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

    /// Test hook: lose the hold's connection without releasing it, as a
    /// crash would.
    #[cfg(test)]
    pub(super) fn drop_hold_connection() -> bool {
        take_hold().is_some()
    }

    fn system() -> Option<Connection> {
        crate::dbus::system()
            .map_err(|e| log::debug!("No system bus for power profiles: {e}"))
            .ok()
    }

    pub(super) fn set(name: &str) -> Option<String> {
        set_on(system()?, name)
    }

    pub(super) fn restore(prev: &str) {
        restore_with(system, prev);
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
        if prev.is_empty() || ctl(&["get"]).is_some_and(|cur| cur == prev) {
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
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use zbus::blocking::{connection, Connection};
    use zbus::zvariant::{OwnedValue, Str};

    use super::imp::{drop_hold_connection, restore_with, set_on};

    /// A pre-HoldProfile power-profiles-daemon: ActiveProfile only.
    struct LegacyPpd(Arc<Mutex<String>>);

    #[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
    impl LegacyPpd {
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

    /// examples/mock_power_profiles on `bus`, and its stdout lines.
    fn mock(bus: &Bus) -> Option<(Child, Receiver<String>)> {
        // target/<profile>/deps/<test binary> -> target/<profile>/examples/
        let exe = std::env::current_exe().ok()?;
        let path = exe.parent()?.parent()?.join("examples/mock_power_profiles");
        let mut child = Command::new(&path)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.1)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| eprintln!("{}: {e}; skipping", path.display()))
            .ok()?;
        let out = child.stdout.take()?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Some((child, rx))
    }

    fn next(rx: &Receiver<String>) -> String {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("mock_power_profiles said nothing")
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
        assert_eq!(set_on(client(), "performance"), None);

        // Old daemon without HoldProfile: ActiveProfile is set and restored
        let active = Arc::new(Mutex::new("balanced".to_owned()));
        let legacy: Connection = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .name("org.freedesktop.UPower.PowerProfiles")
            .unwrap()
            .serve_at(
                "/org/freedesktop/UPower/PowerProfiles",
                LegacyPpd(active.clone()),
            )
            .unwrap()
            .build()
            .unwrap();
        let prev = set_on(client(), "performance");
        assert_eq!(prev.as_deref(), Some("balanced"));
        assert_eq!(*active.lock().unwrap(), "performance");
        assert!(!drop_hold_connection());
        // Already there / unknown profile: no change, nothing to restore
        assert_eq!(set_on(client(), "performance"), None);
        assert_eq!(set_on(client(), "turbo"), None);
        assert_eq!(*active.lock().unwrap(), "performance");
        restore_with(|| Some(client()), &prev.unwrap());
        assert_eq!(*active.lock().unwrap(), "balanced");
        drop(legacy);

        // Current daemon: the profile is held
        let Some((mut ppd, rx)) = mock(&bus) else {
            return;
        };
        assert_eq!(next(&rx), "ready");
        let prev = set_on(client(), "performance");
        assert_eq!(prev.as_deref(), Some("balanced"));
        assert_eq!(next(&rx), "ActiveProfile=performance");
        // Releasing the hold returns to the profile from before it
        restore_with(|| None, "ignored");
        assert_eq!(next(&rx), "ActiveProfile=balanced");

        // Non-holdable profiles are set; switching releases an earlier hold
        assert_eq!(set_on(client(), "power-saver").as_deref(), Some("balanced"));
        assert_eq!(next(&rx), "ActiveProfile=power-saver");
        assert_eq!(set_on(client(), "performance").as_deref(), Some("balanced"));
        assert_eq!(next(&rx), "ActiveProfile=balanced");
        assert_eq!(next(&rx), "ActiveProfile=performance");

        // Losing the connection (a crash) releases the hold too
        assert!(drop_hold_connection());
        assert_eq!(next(&rx), "ActiveProfile=balanced");

        let _ = ppd.kill();
        let _ = ppd.wait();
    }
}
