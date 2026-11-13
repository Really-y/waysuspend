//! Test/benchmark helper: a Wayland xdg-shell toplevel with the given
//! app_id/title that, with --busy, burns CPU incrementing a counter in a
//! shared file so the work done while unfocused can be measured.
//!
//!   wl_victim --app-id ID [--title T] [--busy] [--counter FILE]

use std::fs::OpenOptions;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU64, Ordering};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

struct St {
    configured: bool,
    closed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for St {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            base.pong(serial);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for St {
    fn event(
        st: &mut Self,
        s: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            s.ack_configure(serial);
            st.configured = true;
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for St {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = ev {
            st.closed = true;
        }
    }
}
delegate_noop!(St: ignore wl_compositor::WlCompositor);
delegate_noop!(St: ignore wl_surface::WlSurface);
delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: ignore wl_shm_pool::WlShmPool);
delegate_noop!(St: ignore wl_buffer::WlBuffer);

fn main() {
    let mut app_id = "wl_victim".to_owned();
    let mut title = "wl_victim".to_owned();
    let mut counter_path = None;
    let mut busy = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--app-id" => app_id = args.next().unwrap(),
            "--title" => title = args.next().unwrap(),
            "--counter" => counter_path = args.next(),
            "--busy" => busy = true,
            _ => {}
        }
    }

    let conn = Connection::connect_to_env().expect("cannot connect to Wayland");
    let (globals, mut queue) = registry_queue_init::<St>(&conn).unwrap();
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=4, ()).unwrap();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
    let wm: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).unwrap();

    let surface = compositor.create_surface(&qh, ());
    let xsurface = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xsurface.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id);
    toplevel.set_title(title);
    surface.commit();
    let mut st = St {
        configured: false,
        closed: false,
    };
    while !st.configured {
        queue.blocking_dispatch(&mut st).unwrap();
    }

    let (w, h) = (64i32, 64i32);
    let file = tempfile::tempfile().unwrap();
    file.set_len((w * h * 4) as u64).unwrap();
    let pool = shm.create_pool(file.as_fd(), w * h * 4, &qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, w, h);
    surface.commit();
    conn.flush().unwrap();

    // Shared counter; plain local otherwise
    let counter: &'static AtomicU64 = match counter_path {
        Some(p) => {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(p)
                .unwrap();
            f.set_len(8).unwrap();
            let map = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    8,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    std::os::fd::AsRawFd::as_raw_fd(&f),
                    0,
                )
            };
            unsafe { &*(map as *const AtomicU64) }
        }
        None => Box::leak(Box::new(AtomicU64::new(0))),
    };

    if busy {
        std::thread::spawn(move || loop {
            for _ in 0..200_000 {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    while !st.closed {
        if queue.blocking_dispatch(&mut st).is_err() {
            break;
        }
    }
}
