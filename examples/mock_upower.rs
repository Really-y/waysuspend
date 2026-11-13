//! Test helper: a minimal org.freedesktop.UPower on $DBUS_SYSTEM_BUS_ADDRESS.
//! SIGUSR1 toggles OnBattery and emits PropertiesChanged, like upowerd does
//! on (un)plugging AC.
//!
//!   mock_upower [--on-battery]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use zbus::zvariant::Value;

struct UPower(Arc<AtomicBool>);

#[zbus::interface(name = "org.freedesktop.UPower")]
impl UPower {
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

fn main() {
    let on_battery = Arc::new(AtomicBool::new(
        std::env::args().any(|a| a == "--on-battery"),
    ));
    let conn = zbus::blocking::connection::Builder::system()
        .unwrap()
        .name("org.freedesktop.UPower")
        .unwrap()
        .serve_at("/org/freedesktop/UPower", UPower(on_battery.clone()))
        .unwrap()
        .build()
        .unwrap();
    println!("ready");

    let mut signals = signal_hook::iterator::Signals::new([libc::SIGUSR1]).unwrap();
    for _ in signals.forever() {
        let v = !on_battery.load(Ordering::SeqCst);
        on_battery.store(v, Ordering::SeqCst);
        let changed: HashMap<&str, Value> = HashMap::from([("OnBattery", Value::from(v))]);
        conn.emit_signal(
            None::<&str>,
            "/org/freedesktop/UPower",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &("org.freedesktop.UPower", changed, Vec::<&str>::new()),
        )
        .unwrap();
        println!("OnBattery={}", v as i32);
    }
}
