//! AC / battery monitoring: UPower's OnBattery property over D-Bus (event
//! driven, zero wake-ups), else /sys/class/power_supply polled every 10 s.
//! WAYSUSPEND_POWER=battery|ac pins the state.

use std::time::Duration;

use crate::backend::{Event, Tx};

pub const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Same semantics as waysuspend 1.x: no online AC adapter means battery.
pub fn sysfs_on_ac() -> bool {
    let Ok(dir) = std::fs::read_dir("/sys/class/power_supply") else {
        log::warn!("Cannot read battery/AC status from /sys/class/power_supply");
        return false;
    };
    dir.flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with("hid")) // HID devices, GH-38
        .any(|e| std::fs::read_to_string(e.path().join("online")).is_ok_and(|s| s.trim() == "1"))
}

#[cfg(feature = "dbus")]
fn try_upower(tx: &Tx) -> bool {
    use zbus::blocking::{Connection, Proxy};
    let setup = || -> zbus::Result<(Proxy<'static>, bool)> {
        let conn = Connection::system()?;
        let proxy = Proxy::new_owned(
            conn,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )?;
        let on_battery = proxy.get_property::<bool>("OnBattery")?;
        Ok((proxy, on_battery))
    };
    match setup() {
        Ok((proxy, on_battery)) => {
            log::debug!("Monitoring power state via UPower");
            let _ = tx.send(Event::Power(on_battery));
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("upower".into())
                .spawn(move || {
                    for change in proxy.receive_property_changed::<bool>("OnBattery") {
                        if let Ok(v) = change.get() {
                            if tx.send(Event::Power(v)).is_err() {
                                return;
                            }
                        }
                    }
                })
                .is_ok()
        }
        Err(e) => {
            log::debug!("UPower unavailable ({e})");
            false
        }
    }
}

#[cfg(not(feature = "dbus"))]
fn try_upower(_: &Tx) -> bool {
    false
}

pub fn start(tx: &Tx) {
    if let Ok(forced) =
        std::env::var("WAYSUSPEND_POWER").or_else(|_| std::env::var("XSUSPENDER_POWER"))
    {
        if !forced.is_empty() {
            log::debug!("Power state pinned by WAYSUSPEND_POWER={forced}");
            let _ = tx.send(Event::Power(forced.eq_ignore_ascii_case("battery")));
            return;
        }
    }
    if try_upower(tx) {
        return;
    }
    log::debug!(
        "Polling /sys/class/power_supply every {}s",
        POLL_INTERVAL.as_secs()
    );
    let tx = tx.clone();
    let _ = std::thread::Builder::new()
        .name("power-poll".into())
        .spawn(move || loop {
            if tx.send(Event::Power(!sysfs_on_ac())).is_err() {
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        });
}
