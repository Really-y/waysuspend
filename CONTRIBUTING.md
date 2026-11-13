Hacking
=======

Layout
------

    src/main.rs          command line, main loop
    src/core.rs          when to stop / resume what (backend-agnostic)
    src/config.rs        rules (INI file)
    src/proc.rs          pidfd signalling, /proc subtree, app_id -> PID heuristic
    src/state.rs         crash-recovery record, single-instance lock
    src/power.rs         UPower / sysfs battery monitoring
    src/exec.rs          exec_suspend / exec_resume scripts
    src/backend/*.rs     sway, hyprland, niri, kwin, wlr, x11
    examples/            test & benchmark helpers (wl_victim, mock_upower, bench_subtree)
    tests/integration.py end-to-end tests against real headless compositors
    bench/               benchmarks vs upstream 1.x

Backends run on their own threads and send `backend::Event`s over a channel;
the core owns all state on the main thread. A new backend only needs to
emit `Upsert`, `Remove` and `Active` events (see `backend/niri.rs` for a
compact example) and report `Lost` when its connection breaks.


Building and testing
--------------------

    cargo build --release
    cargo test                       # unit tests
    make check                       # rustfmt + clippy -D warnings
    make integration                 # needs the headless compositors below

Integration test dependencies on Debian/Ubuntu:

    sudo apt install sway labwc kwin-wayland xwayland xvfb openbox xterm \
                     xdotool dbus

Build only some backends with cargo features, e.g. a Wayland-only binary:

    cargo build --release --no-default-features --features wlr,dbus

Debug logging: `waysuspend --verbose` (or `G_MESSAGES_DEBUG=waysuspend`).


Benchmarks
----------

    cargo build --release --bins --examples
    python3 bench/run_benchmarks.py --build target/release \
        --upstream /path/to/xsuspender-1.x [--c2 /path/to/c-prototype]
    ./target/release/examples/bench_subtree 50 10
