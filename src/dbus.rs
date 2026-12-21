//! D-Bus connections that keep the daemon wake-up free.
//!
//! When zbus connects to a bus address itself, it does the blocking
//! `connect()` on the `blocking` crate's thread pool. That pool's thread then
//! lives for the rest of the process and wakes up every 500 ms. Connecting
//! the Unix socket ourselves and handing it to zbus avoids the pool.

use std::os::unix::net::{SocketAddr, UnixStream};

use zbus::blocking::{connection::Builder, Connection};

fn unescape(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The Unix socket of a D-Bus address ("unix:path=…" or "unix:abstract=…";
/// the first usable one of a ';'-separated list). None for anything else.
pub fn socket_addr(address: &str) -> Option<SocketAddr> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    address.split(';').find_map(|entry| {
        let params = entry.strip_prefix("unix:")?;
        params.split(',').find_map(|kv| {
            let (key, value) = kv.split_once('=')?;
            let value = unescape(value)?;
            match key {
                "path" => SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(&value)).ok(),
                "abstract" => SocketAddr::from_abstract_name(&value).ok(),
                _ => None,
            }
        })
    })
}

fn connect(address: &str) -> zbus::Result<Connection> {
    match socket_addr(address) {
        Some(addr) => {
            let stream =
                UnixStream::connect_addr(&addr).map_err(|e| zbus::Error::InputOutput(e.into()))?;
            Builder::async_io_unix_stream(stream).build()
        }
        // Other transports (tcp, launchd, …): let zbus do it
        None => Builder::address(address)?.build(),
    }
}

fn env_address(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

pub fn system() -> zbus::Result<Connection> {
    connect(
        &env_address("DBUS_SYSTEM_BUS_ADDRESS")
            .unwrap_or_else(|| "unix:path=/var/run/dbus/system_bus_socket".into()),
    )
}

pub fn session() -> zbus::Result<Connection> {
    match env_address("DBUS_SESSION_BUS_ADDRESS") {
        Some(address) => connect(&address),
        None => {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .ok_or_else(|| zbus::Error::Address("No session bus address".into()))?;
            let path = std::path::Path::new(&runtime).join("bus");
            let stream =
                UnixStream::connect(path).map_err(|e| zbus::Error::InputOutput(e.into()))?;
            Builder::async_io_unix_stream(stream).build()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::linux::net::SocketAddrExt;

    #[test]
    fn addresses() {
        let p = socket_addr("unix:path=/run/dbus/system_bus_socket").unwrap();
        assert_eq!(
            p.as_pathname().unwrap(),
            std::path::Path::new("/run/dbus/system_bus_socket")
        );
        let a = socket_addr("unix:abstract=/tmp/dbus-x%2dy,guid=abc").unwrap();
        assert_eq!(a.as_abstract_name().unwrap(), b"/tmp/dbus-x-y");
        let l = socket_addr("tcp:host=h,port=1;unix:guid=1,path=/b").unwrap();
        assert_eq!(l.as_pathname().unwrap(), std::path::Path::new("/b"));
        assert!(socket_addr("tcp:host=localhost,port=1").is_none());
        assert!(socket_addr("unix:path=/x%zz").is_none());
    }
}
