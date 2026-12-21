//! Test helper: a minimal power-profiles-daemon
//! (org.freedesktop.UPower.PowerProfiles) on $DBUS_SYSTEM_BUS_ADDRESS.
//! Prints "ready", then "ActiveProfile=<name>" on every change, so tests can
//! follow what waysuspend's game mode switches to.
//!
//!   mock_power_profiles [INITIAL_PROFILE]     (default: balanced)

use std::collections::HashMap;
use std::io::Write;

use zbus::zvariant::{OwnedValue, Str};

const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

struct PowerProfiles(String);

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.0.clone()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, profile: String) -> zbus::Result<()> {
        if !PROFILES.contains(&profile.as_str()) {
            return Err(zbus::fdo::Error::InvalidArgs(format!("Invalid profile {profile}")).into());
        }
        println!("ActiveProfile={profile}");
        let _ = std::io::stdout().flush();
        self.0 = profile;
        Ok(())
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        PROFILES
            .iter()
            .map(|p| HashMap::from([("Profile".to_owned(), OwnedValue::from(Str::from(*p)))]))
            .collect()
    }
}

fn main() {
    let initial = std::env::args().nth(1).unwrap_or_else(|| "balanced".into());
    let _conn = zbus::blocking::connection::Builder::system()
        .unwrap()
        .name("org.freedesktop.UPower.PowerProfiles")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            PowerProfiles(initial),
        )
        .unwrap()
        .build()
        .unwrap();
    println!("ready");
    let _ = std::io::stdout().flush();
    loop {
        std::thread::park();
    }
}
