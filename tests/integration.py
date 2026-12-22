#!/usr/bin/env python3
"""
End-to-end tests of waysuspend against real compositors (headless) and
protocol-faithful mocks.

    cargo build --release --bins --examples
    tests/integration.py --build target/release [-k PATTERN] [-v]

Each scenario runs the same lifecycle against a backend:

  1. A CPU-burning "victim" window and the daemon are started.
  2. Another window takes focus      -> victim gets SIGSTOPped (and stops working).
  3. That window closes, focus returns -> victim is SIGCONTed.
  4. Victim suspended again, daemon SIGKILLed -> a restarted daemon recovers it.
  5. Victim suspended again, compositor dies  -> daemon resumes it, exits 3.

Compositors that are not installed are skipped. Requires Linux.
"""

import argparse
import json
import os
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest

BUILD = None
EXIT_BACKEND_LOST = 3


def first_existing(*paths):
    for p in paths:
        if os.path.exists(p):
            return p
    return paths[0]


def BIN():
    """The waysuspend binary (cargo target dir, or a CMake build dir)."""
    return first_existing(os.path.join(BUILD, "waysuspend"), os.path.join(BUILD, "src", "waysuspend"))


def HELPER(name):
    """Test helpers: cargo examples, or CMake tests/ binaries."""
    return first_existing(os.path.join(BUILD, "examples", name), os.path.join(BUILD, "tests", name))


def proc_state(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            return f.read().rsplit(")", 1)[1].split()[0]
    except (FileNotFoundError, ProcessLookupError, IndexError):
        return None


def children(pid):
    out = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout
    return [int(p) for p in out.split()]


def wait_for(pred, timeout=5.0, interval=0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = pred()
        if value:
            return value
        time.sleep(interval)
    return pred()


def read_until(fd, text, timeout=10):
    """Read from a terminal, which may deliver output in arbitrary pieces."""
    out, deadline = b"", time.time() + timeout
    while text not in out:
        left = deadline - time.time()
        if left <= 0 or not select.select([fd], [], [], left)[0]:
            raise AssertionError(f"{text!r} not found in {out!r}")
        out += os.read(fd, 4096)
    return out


def read_counter(path):
    try:
        with open(path, "rb") as f:
            return int.from_bytes(f.read(8), sys.byteorder)
    except FileNotFoundError:
        return 0


CONFIG = """
[Default]
suspend_delay = 1
resume_every = 0
only_on_battery = false

[Victim]
match_app_id_contains = xsusvictim
suspend_subtree_pattern = .
"""


class Daemon:
    def __init__(self, env, tmp, backend=None):
        self.env, self.tmp, self.backend = env, tmp, backend
        self.conf = os.path.join(tmp, "waysuspend.conf")
        with open(self.conf, "w") as f:
            f.write(CONFIG)
        self.proc = None
        self.n = 0

    def start(self):
        self.n += 1
        self.log = os.path.join(self.tmp, f"daemon{self.n}.log")
        cmd = [BIN(), "-v", "-c", self.conf]
        if self.backend:
            cmd += ["-b", self.backend]
        with open(self.log, "w") as log:
            self.proc = subprocess.Popen(cmd, env=self.env, stdout=log,
                                         stderr=subprocess.STDOUT)
        ok = wait_for(lambda: "Using backend" in self.output() or self.proc.poll() is not None, 20)
        if self.proc.poll() is not None:
            raise AssertionError("daemon exited early:\n" + self.output())
        return ok

    def output(self):
        try:
            with open(self.log) as f:
                return f.read()
        except FileNotFoundError:
            return ""

    def backend_used(self):
        for line in self.output().splitlines():
            if "Using backend '" in line:
                return line.split("Using backend '")[1].split("'")[0]
        return None

    def stop(self, sig=signal.SIGTERM):
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(sig)
            try:
                return self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        return self.proc.returncode if self.proc else None


class Compositor:
    """Base: env + window spawning + teardown."""
    name = "?"
    backend = None

    def __init__(self, tmp):
        self.tmp = tmp
        self.procs = []
        self.runtime = os.path.join(tmp, "run")
        os.makedirs(self.runtime, mode=0o700)
        self.env = {k: v for k, v in os.environ.items()
                    if k not in ("DISPLAY", "WAYLAND_DISPLAY", "SWAYSOCK", "NIRI_SOCKET",
                                 "HYPRLAND_INSTANCE_SIGNATURE", "XDG_CURRENT_DESKTOP",
                                 "KDE_FULL_SESSION", "G_MESSAGES_DEBUG")}
        self.env["XDG_RUNTIME_DIR"] = self.runtime
        self.env["WAYSUSPEND_STATE_DIR"] = os.path.join(tmp, "state")

    def spawn(self, cmd, env=None, tty=subprocess.DEVNULL, **kw):
        p = subprocess.Popen(cmd, env=env or self.env, stdout=tty, stderr=tty, **kw)
        self.procs.append(p)
        return p

    # Wayland compositors: wl_victim clients
    def open_window(self, app_id, title, busy=False):
        exe = HELPER("wl_victim")
        if app_id == "xsusvictim":
            # Named like its app_id so the heuristic (wlr backend) can find it
            exe = os.path.join(self.tmp, "xsusvictim")
            if not os.path.exists(exe):
                shutil.copy(HELPER("wl_victim"), exe)
        cmd = [exe, "--app-id", app_id, "--title", title]
        if busy:
            self.counter = os.path.join(self.tmp, "counter")
            cmd += ["--busy", "--counter", self.counter]
        return self.spawn(cmd)

    def work_pid(self, victim):
        return victim.pid

    def stop(self):
        for p in reversed(self.procs):
            try:
                os.kill(p.pid, signal.SIGCONT)
                p.kill()
                p.wait(5)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                pass

    def kill_compositor(self):
        raise NotImplementedError


def wait_socket(path, timeout=10):
    return wait_for(lambda: os.path.exists(path), timeout)


class Sway(Compositor):
    name, backend, binary = "sway", "sway", "sway"

    def start(self):
        cfg = os.path.join(self.tmp, "sway.cfg")
        with open(cfg, "w") as f:
            f.write("output HEADLESS-1 resolution 1280x720\nxwayland enable\n")
        env = dict(self.env, WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1",
                   WLR_RENDERER="pixman")
        self.comp = self.spawn(["sway", "-c", cfg], env=env)
        assert wait_for(lambda: [f for f in os.listdir(self.runtime) if f.startswith("sway-ipc")])
        sock = [f for f in os.listdir(self.runtime) if f.startswith("sway-ipc")][0]
        self.env["SWAYSOCK"] = os.path.join(self.runtime, sock)
        self.env["WAYLAND_DISPLAY"] = "wayland-1"
        assert wait_socket(os.path.join(self.runtime, "wayland-1"))

    def kill_compositor(self):
        subprocess.run(["swaymsg", "exit"], env=self.env, capture_output=True)


class SwayWlr(Sway):
    """sway driven through the generic wlr-foreign-toplevel backend"""
    name, backend = "sway-wlr", "wlr"


class SwayXWayland(Sway):
    """X11 apps under sway (XWayland), seen through sway's IPC"""
    name = "sway-xwayland"
    binary = "Xwayland"

    def start(self):
        super().start()
        # Ask sway for the DISPLAY it gave XWayland
        out = os.path.join(self.tmp, "display")
        subprocess.run(["swaymsg", "exec", f"echo $DISPLAY > {out}"], env=self.env,
                       capture_output=True)
        assert wait_for(lambda: os.path.exists(out) and open(out).read().strip())
        self.xenv = dict(self.env, DISPLAY=open(out).read().strip())

    def open_window(self, app_id, title, busy=False):
        cmd = ["xterm", "-name", app_id, "-T", title]
        if busy:
            cmd += ["-e", "sh", "-c", "while :; do :; done"]
        return self.spawn(cmd, env=self.xenv)

    def work_pid(self, victim):
        kids = wait_for(lambda: children(victim.pid))
        return kids[0]


class Labwc(Compositor):
    name, backend, binary = "labwc", "wlr", "labwc"

    def start(self):
        cfgdir = os.path.join(self.tmp, "labwc")
        os.makedirs(cfgdir)
        env = dict(self.env, WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1",
                   WLR_RENDERER="pixman")
        self.comp = self.spawn(["labwc", "-C", cfgdir], env=env)
        assert wait_socket(os.path.join(self.runtime, "wayland-0"))
        self.env["WAYLAND_DISPLAY"] = "wayland-0"

    def kill_compositor(self):
        self.comp.terminate()


class KWin(Compositor):
    name, backend, binary = "kwin", "kwin", "kwin_wayland"

    def start(self):
        out = subprocess.run(["dbus-daemon", "--session", "--fork", "--print-address=1",
                              "--print-pid=1"], env=self.env, capture_output=True, text=True)
        addr, pid = out.stdout.split()[:2]
        self.dbus_pid = int(pid)
        self.env["DBUS_SESSION_BUS_ADDRESS"] = addr
        self.env["XDG_CURRENT_DESKTOP"] = "KDE"
        # The packaged binary has file capabilities, which a container may forbid
        kwin = os.path.join(self.tmp, "kwin_wayland")
        shutil.copy(shutil.which("kwin_wayland"), kwin)
        self.comp = self.spawn([kwin, "--virtual", "--no-lockscreen", "--socket", "wayland-k",
                                "--width", "1024", "--height", "768"])
        assert wait_socket(os.path.join(self.runtime, "wayland-k"), 30)
        self.env["WAYLAND_DISPLAY"] = "wayland-k"

    def kill_compositor(self):
        self.comp.terminate()

    def stop(self):
        super().stop()
        try:
            os.kill(self.dbus_pid, signal.SIGTERM)
        except ProcessLookupError:
            pass


class X11(Compositor):
    name, backend, binary = "x11", "x11", "Xvfb"

    def start(self):
        for n in range(90, 120):
            if not os.path.exists(f"/tmp/.X11-unix/X{n}"):
                break
        self.env["DISPLAY"] = f":{n}"
        self.xvfb = self.spawn(["Xvfb", f":{n}", "-screen", "0", "1024x768x24"])
        assert wait_socket(f"/tmp/.X11-unix/X{n}")
        self.wm = self.spawn(["openbox"])
        time.sleep(0.5)

    open_window = SwayXWayland.open_window
    work_pid = SwayXWayland.work_pid

    @property
    def xenv(self):
        return self.env

    def kill_compositor(self):
        self.xvfb.kill()


# ---------------------------------------------------------------------------
# Protocol mocks for compositors that can't run headless here

class MockCompositor(Compositor):
    """Windows are plain processes; the mock reports them like the compositor would."""

    def __init__(self, tmp):
        super().__init__(tmp)
        self.windows = {}       # id -> (pid, app_id, title)
        self.active = 0
        self.next_id = 0x5600
        self.clients = []
        self.lock = threading.Lock()
        self.running = True

    def open_window(self, app_id, title, busy=False):
        cmd = ["sh", "-c", "while :; do :; done"] if busy else ["sleep", "600"]
        p = self.spawn(cmd)
        with self.lock:
            self.next_id += 1
            wid = self.next_id
            self.windows[wid] = (p.pid, app_id, title)
            p.wid = wid
        self.on_open(wid)
        self.set_active(wid)
        return p

    def close_window(self, proc):
        with self.lock:
            self.windows.pop(proc.wid, None)
        self.on_close(proc.wid)
        remaining = list(self.windows)
        self.set_active(remaining[0] if remaining else 0)
        proc.kill()

    def set_active(self, wid):
        self.active = wid
        self.on_active(wid)

    def broadcast(self, data):
        for c in list(self.clients):
            try:
                c.sendall(data)
            except OSError:
                self.clients.remove(c)

    def serve(self, path, handler):
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(path)
        srv.listen(8)
        srv.settimeout(0.2)

        def loop():
            while self.running:
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                threading.Thread(target=handler, args=(conn,), daemon=True).start()
            srv.close()
        threading.Thread(target=loop, daemon=True).start()

    def kill_compositor(self):
        self.running = False
        for c in self.clients:
            try:
                c.shutdown(socket.SHUT_RDWR)
                c.close()
            except OSError:
                pass
        self.clients.clear()

    def stop(self):
        self.kill_compositor()
        super().stop()


class MockHyprland(MockCompositor):
    name, backend, binary = "hyprland-mock", "hyprland", None

    def start(self):
        sig = "abc123_1700000000_1234"
        self.dir = os.path.join(self.runtime, "hypr", sig)
        os.makedirs(self.dir)
        self.env["HYPRLAND_INSTANCE_SIGNATURE"] = sig
        self.serve(os.path.join(self.dir, ".socket.sock"), self.handle_request)
        self.serve(os.path.join(self.dir, ".socket2.sock"), self.clients.append)

    def client_json(self, wid):
        pid, app_id, title = self.windows[wid]
        return {"address": hex(wid), "pid": pid, "class": app_id, "initialClass": app_id,
                "title": title, "xwayland": False}

    def handle_request(self, conn):
        cmd = conn.recv(4096).decode()
        with self.lock:
            if cmd == "j/clients":
                reply = [self.client_json(w) for w in self.windows]
            elif cmd == "j/activewindow":
                reply = self.client_json(self.active) if self.active in self.windows else {}
            else:
                reply = "unknown request"
        conn.sendall(json.dumps(reply).encode())
        conn.close()

    def on_open(self, wid):
        pid, app_id, title = self.windows[wid]
        self.broadcast(f"openwindow>>{wid:x},1,{app_id},{title}\n".encode())

    def on_close(self, wid):
        self.broadcast(f"closewindow>>{wid:x}\n".encode())

    def on_active(self, wid):
        if wid:
            self.broadcast(f"activewindow>>x,y\nactivewindowv2>>{wid:x}\n".encode())
        else:
            self.broadcast(b"activewindow>>,\nactivewindowv2>>\n")


class MockNiri(MockCompositor):
    name, backend, binary = "niri-mock", "niri", None

    def start(self):
        path = os.path.join(self.runtime, "niri.sock")
        self.env["NIRI_SOCKET"] = path
        self.serve(path, self.handle)

    def win_json(self, wid):
        pid, app_id, title = self.windows[wid]
        return {"id": wid, "title": title, "app_id": app_id, "pid": pid, "workspace_id": 1,
                "is_focused": wid == self.active, "is_floating": False}

    def handle(self, conn):
        f = conn.makefile("rb")
        if json.loads(f.readline()) != "EventStream":
            conn.close()
            return
        with self.lock:
            conn.sendall(b'{"Ok":"Handled"}\n')
            conn.sendall((json.dumps({"WorkspacesChanged": {"workspaces": []}}) + "\n").encode())
            conn.sendall((json.dumps({"WindowsChanged": {"windows": [
                self.win_json(w) for w in self.windows]}}) + "\n").encode())
            self.clients.append(conn)

    def send(self, obj):
        self.broadcast((json.dumps(obj) + "\n").encode())

    def on_open(self, wid):
        self.send({"WindowOpenedOrChanged": {"window": self.win_json(wid)}})

    def on_close(self, wid):
        self.send({"WindowClosed": {"id": wid}})

    def on_active(self, wid):
        self.send({"WindowFocusChanged": {"id": wid or None}})


# ---------------------------------------------------------------------------

class Lifecycle:
    COMPOSITOR = None

    def setUp(self):
        comp = self.COMPOSITOR
        for tool in filter(None, [comp.binary]):
            if not shutil.which(tool):
                self.skipTest(f"{tool} not installed")
        self.tmp = tempfile.mkdtemp(prefix=f"xsus-{comp.name}-")
        self.comp = comp(self.tmp)
        self.comp.start()
        self.daemon = Daemon(self.comp.env, self.tmp, self.comp.backend)

    def tearDown(self):
        self.daemon.stop(signal.SIGKILL)
        self.comp.stop()
        if os.environ.get("KEEP_TMP"):
            print("kept", self.tmp)
        else:
            shutil.rmtree(self.tmp, ignore_errors=True)

    def close(self, proc):
        if isinstance(self.comp, MockCompositor):
            self.comp.close_window(proc)
        else:
            proc.terminate()
            proc.wait(5)

    def assertState(self, pid, stopped, timeout, msg):
        if stopped:
            ok = wait_for(lambda: proc_state(pid) == "T", timeout)
        else:
            ok = wait_for(lambda: proc_state(pid) not in ("T", None), timeout)
        if not ok:
            self.fail(f"{msg}: pid {pid} state={proc_state(pid)}\n--- daemon log ---\n"
                      + self.daemon.output()[-3000:])

    def test_lifecycle(self):
        comp, daemon = self.comp, self.daemon
        victim = comp.open_window("xsusvictim", "Victim", busy=True)
        work = comp.work_pid(victim)
        time.sleep(0.7)

        daemon.start()
        self.assertEqual(daemon.backend_used(), comp.backend)
        time.sleep(0.3)

        # 1. Focus moves away -> suspended
        other = comp.open_window("other", "Other")
        self.assertState(victim.pid, True, 5, "victim not suspended after losing focus")
        self.assertState(work, True, 2, "victim's worker not suspended")
        if getattr(comp, "counter", None):
            before = read_counter(comp.counter)
            time.sleep(0.5)
            self.assertEqual(read_counter(comp.counter), before, "victim kept working")

        # 2. Focus returns -> resumed promptly
        self.close(other)
        self.assertState(victim.pid, False, 1.5, "victim not resumed on focus")
        self.assertState(work, False, 1.5, "victim's worker not resumed")

        # 3. Daemon SIGKILLed while victim suspended -> restart recovers it
        other = comp.open_window("other", "Other")
        self.assertState(victim.pid, True, 5, "victim not re-suspended")
        daemon.stop(signal.SIGKILL)
        time.sleep(0.3)
        self.assertEqual(proc_state(victim.pid), "T")
        daemon.start()
        self.assertState(victim.pid, False, 2, "restarted daemon didn't recover victim")
        self.assertState(work, False, 2, "restarted daemon didn't recover worker")

        # 4. Compositor dies while victim suspended -> resumed, exit status 3
        self.close(other)
        time.sleep(0.5)
        other = comp.open_window("other", "Other")
        self.assertState(victim.pid, True, 5, "victim not suspended before compositor loss")
        comp.kill_compositor()
        try:
            rc = daemon.proc.wait(15)
        except subprocess.TimeoutExpired:
            self.fail("daemon didn't exit after compositor loss:\n" + daemon.output()[-2000:])
        self.assertEqual(rc, EXIT_BACKEND_LOST, daemon.output()[-2000:])
        self.assertNotEqual(proc_state(work), "T", "worker left frozen after compositor loss")


def make_case(comp):
    return type(f"Test_{comp.name.replace('-', '_')}", (Lifecycle, unittest.TestCase),
                {"COMPOSITOR": comp})


COMPOSITORS = [Sway, SwayWlr, SwayXWayland, Labwc, KWin, X11, MockHyprland, MockNiri]
for _c in COMPOSITORS:
    globals()[f"Test_{_c.name.replace('-', '_')}"] = make_case(_c)
del _c


class TestMisc(unittest.TestCase):
    def test_no_session(self):
        env = {k: v for k, v in os.environ.items()
               if k not in ("DISPLAY", "WAYLAND_DISPLAY", "SWAYSOCK", "NIRI_SOCKET",
                            "HYPRLAND_INSTANCE_SIGNATURE", "XDG_CURRENT_DESKTOP")}
        with tempfile.TemporaryDirectory() as tmp:
            conf = os.path.join(tmp, "c.conf")
            open(conf, "w").write(CONFIG)
            env["WAYSUSPEND_STATE_DIR"] = tmp
            r = subprocess.run([BIN(), "-c", conf,
                                "--startup-timeout", "0"], env=env, capture_output=True,
                               text=True, timeout=10)
        # Upstream segfaulted here; we exit cleanly with a helpful message
        self.assertEqual(r.returncode, 1)
        self.assertIn("No usable window-system backend", r.stderr)

    def test_single_instance(self):
        with tempfile.TemporaryDirectory() as tmp:
            comp = MockNiri(tmp)
            comp.start()
            d1 = Daemon(comp.env, tmp, "niri")
            d1.start()
            r = subprocess.run([BIN(), "-c", d1.conf],
                               env=comp.env, capture_output=True, text=True, timeout=10)
            self.assertEqual(r.returncode, 1)
            self.assertIn("already running", r.stderr)
            self.assertEqual(d1.stop(), 0)
            comp.stop()


    def test_reload_on_sighup(self):
        with tempfile.TemporaryDirectory() as tmp:
            comp = MockNiri(tmp)
            comp.start()
            try:
                victim = comp.open_window("xsusvictim", "Victim", busy=True)
                comp.open_window("other", "Other")    # Victim unfocused
                d = Daemon(comp.env, tmp, "niri")
                with open(d.conf, "w") as f:
                    f.write(CONFIG.replace("xsusvictim", "nomatch"))
                d.start()
                time.sleep(1.5)
                self.assertNotEqual(it_state(victim.pid), "T", "suspended without a rule")

                # New rules apply to windows that are already unfocused
                with open(d.conf, "w") as f:
                    f.write(CONFIG)
                d.proc.send_signal(signal.SIGHUP)
                self.assertTrue(wait_for(lambda: it_state(victim.pid) == "T", 5),
                                "not suspended after reload\n" + d.output()[-1500:])

                # A broken configuration is rejected; the old one stays in force
                with open(d.conf, "w") as f:
                    f.write("[Broken]\nsuspend_delay = soon\n")
                d.proc.send_signal(signal.SIGHUP)
                self.assertTrue(wait_for(lambda: "Keeping the current" in d.output(), 5))
                self.assertIsNone(d.proc.poll())
                self.assertEqual(it_state(victim.pid), "T")

                self.assertEqual(d.stop(), 0)
                self.assertNotEqual(it_state(victim.pid), "T", "left frozen on exit")
            finally:
                comp.stop()


    def test_sighup_from_closed_terminal_exits(self):
        with tempfile.TemporaryDirectory() as tmp:
            comp = MockNiri(tmp)
            comp.start()
            master, slave = os.openpty()
            try:
                d = Daemon(comp.env, tmp, "niri")
                # Logged once the signal handlers are in place
                comp.env["WAYSUSPEND_POWER"] = "ac"
                p = comp.spawn([BIN(), "-v", "-c", d.conf, "-b", "niri"], stdin=slave,
                               start_new_session=True, tty=slave)
                os.close(slave)
                read_until(master, b"Power state pinned")
                p.send_signal(signal.SIGHUP)        # Terminal is alive: reload
                read_until(master, b"Configuration reloaded")
                os.close(master)                    # Terminal closes
                p.send_signal(signal.SIGHUP)
                self.assertEqual(p.wait(5), 0)
            finally:
                comp.stop()

    def test_resume_all_keeps_record_of_running_daemon(self):
        with tempfile.TemporaryDirectory() as tmp:
            comp = MockNiri(tmp)
            comp.start()
            try:
                victim = comp.open_window("xsusvictim", "Victim")
                d = Daemon(comp.env, tmp, "niri")
                d.start()
                comp.open_window("other", "Other")
                self.assertTrue(wait_for(lambda: it_state(victim.pid) == "T", 5))
                r = subprocess.run([BIN(), "--resume-all"], env=comp.env,
                                   capture_output=True, text=True, timeout=10)
                self.assertIn("Resumed 1", r.stdout)
                self.assertNotEqual(it_state(victim.pid), "T")
                with open(os.path.join(tmp, "state", "stopped")) as f:
                    self.assertIn(str(victim.pid), f.read())
                self.assertEqual(d.stop(), 0)
                self.assertFalse(os.path.exists(os.path.join(tmp, "state", "stopped")))
            finally:
                comp.stop()


class TestUPower(unittest.TestCase):
    """OnBattery changes from UPower (on a private 'system' bus) drive suspension"""

    def test_battery_switch(self):
        if not shutil.which("dbus-daemon"):
            self.skipTest("dbus-daemon not installed")
        with tempfile.TemporaryDirectory() as tmp:
            comp = MockNiri(tmp)
            comp.start()
            out = subprocess.run(["dbus-daemon", "--session", "--fork", "--print-address=1",
                                  "--print-pid=1"], capture_output=True, text=True)
            addr, dbus_pid = out.stdout.split()[:2]
            comp.env["DBUS_SYSTEM_BUS_ADDRESS"] = addr
            upower = subprocess.Popen([HELPER("mock_upower")],
                                      env=comp.env, stdout=subprocess.PIPE, text=True)
            try:
                self.assertEqual(upower.stdout.readline().strip(), "ready")
                victim = comp.open_window("xsusvictim", "Victim", busy=True)
                comp.open_window("other", "Other")    # Victim unfocused, on AC
                d = Daemon(comp.env, tmp, "niri")
                with open(d.conf, "w") as f:
                    f.write(CONFIG.replace("only_on_battery = false",
                                           "only_on_battery = true\nresume_for = 1"))
                d.start()
                time.sleep(1.5)
                self.assertNotEqual(it_state(victim.pid), "T", "suspended while on AC")
                self.assertIn("via UPower", d.output())

                upower.send_signal(signal.SIGUSR1)    # Unplug AC
                self.assertEqual(upower.stdout.readline().strip(), "OnBattery=1")
                self.assertTrue(wait_for(lambda: it_state(victim.pid) == "T", 5),
                                "not auto-suspended on battery\n" + d.output()[-1500:])

                upower.send_signal(signal.SIGUSR1)    # Plug AC back in
                self.assertEqual(upower.stdout.readline().strip(), "OnBattery=0")
                self.assertTrue(wait_for(lambda: it_state(victim.pid) not in ("T", None), 3),
                                "not resumed on AC\n" + d.output()[-1500:])
                self.assertEqual(d.stop(), 0)
            finally:
                upower.kill()
                os.kill(int(dbus_pid), signal.SIGTERM)
                comp.stop()


it_state = proc_state


def main():
    global BUILD
    ap = argparse.ArgumentParser()
    ap.add_argument("--build", required=True)
    ap.add_argument("-k", action="append", default=[])
    ap.add_argument("-v", action="store_true")
    args = ap.parse_args()
    BUILD = os.path.abspath(args.build)
    argv = [sys.argv[0]] + (["-v"] if args.v else []) + sum((["-k", k] for k in args.k), [])
    unittest.main(argv=argv)


if __name__ == "__main__":
    main()
