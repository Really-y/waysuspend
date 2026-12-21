//! waysuspend: automatically suspend inactive (unfocused) applications on
//! Wayland and X11 to save battery.

pub mod backend;
pub mod config;
pub mod core;
#[cfg(feature = "dbus")]
pub mod dbus;
pub mod exec;
pub mod power;
pub mod proc;
pub mod profile;
pub mod state;
pub mod usage;
pub mod window;

/// Exit status when the connection to the window system is lost.
pub const EXIT_BACKEND_LOST: i32 = 3;
