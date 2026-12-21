//! Test helper: a minimal power-profiles-daemon
//! (org.freedesktop.UPower.PowerProfiles) on $DBUS_SYSTEM_BUS_ADDRESS.
//! Prints "ready", then "ActiveProfile=<name>" on every effective change, so
//! tests can follow what waysuspend's game mode switches to.
//!
//! Like ppd, HoldProfile ("performance" / "power-saver") overrides
//! ActiveProfile until the hold is released, or its holder leaves the bus;
//! the last release restores the profile from before the holds. Setting
//! ActiveProfile releases all holds.
//!
//!   mock_power_profiles [INITIAL_PROFILE]     (default: balanced)

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use zbus::message::Header;
use zbus::zvariant::{OwnedValue, Str};

const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

struct Hold {
    cookie: u32,
    profile: String,
    holder: String,
}

struct State {
    /// The profile when no hold is active.
    base: String,
    holds: Vec<Hold>,
    next_cookie: u32,
    /// Last printed effective profile.
    shown: String,
}

impl State {
    fn effective(&self) -> String {
        if self.holds.iter().any(|h| h.profile == "power-saver") {
            "power-saver".into()
        } else if self.holds.is_empty() {
            self.base.clone()
        } else {
            "performance".into()
        }
    }

    fn changed(&mut self) {
        let now = self.effective();
        if now != self.shown {
            println!("ActiveProfile={now}");
            let _ = std::io::stdout().flush();
            self.shown = now;
        }
    }
}

struct PowerProfiles(Arc<Mutex<State>>);

fn invalid(msg: String) -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs(msg)
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.0.lock().unwrap().effective()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, profile: String) -> zbus::Result<()> {
        if !PROFILES.contains(&profile.as_str()) {
            return Err(invalid(format!("Invalid profile {profile}")).into());
        }
        let mut st = self.0.lock().unwrap();
        st.holds.clear();
        st.base = profile;
        st.changed();
        Ok(())
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        PROFILES
            .iter()
            .map(|p| HashMap::from([("Profile".to_owned(), OwnedValue::from(Str::from(*p)))]))
            .collect()
    }

    fn hold_profile(
        &mut self,
        profile: String,
        _reason: String,
        _application_id: String,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<u32> {
        if profile != "performance" && profile != "power-saver" {
            return Err(invalid(format!(
                "Only performance and power-saver can be held, not {profile}"
            )));
        }
        let holder = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let mut st = self.0.lock().unwrap();
        st.next_cookie += 1;
        let cookie = st.next_cookie;
        st.holds.push(Hold {
            cookie,
            profile,
            holder,
        });
        st.changed();
        Ok(cookie)
    }

    fn release_profile(&mut self, cookie: u32) -> zbus::fdo::Result<()> {
        let mut st = self.0.lock().unwrap();
        let before = st.holds.len();
        st.holds.retain(|h| h.cookie != cookie);
        if st.holds.len() == before {
            return Err(invalid(format!("No hold with cookie {cookie}")));
        }
        st.changed();
        Ok(())
    }
}

fn main() {
    let initial = std::env::args().nth(1).unwrap_or_else(|| "balanced".into());
    let state = Arc::new(Mutex::new(State {
        shown: initial.clone(),
        base: initial,
        holds: Vec::new(),
        next_cookie: 0,
    }));
    let conn = zbus::blocking::connection::Builder::system()
        .unwrap()
        .name("org.freedesktop.UPower.PowerProfiles")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            PowerProfiles(state.clone()),
        )
        .unwrap()
        .build()
        .unwrap();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
    let owners = dbus.receive_name_owner_changed().unwrap();
    println!("ready");
    let _ = std::io::stdout().flush();

    // A holder that leaves the bus (exits, crashes) loses its holds
    for signal in owners {
        let Ok(args) = signal.args() else { continue };
        if args.new_owner().is_some() {
            continue;
        }
        let gone = args.name().to_string();
        let mut st = state.lock().unwrap();
        st.holds.retain(|h| h.holder != gone);
        st.changed();
    }
}
