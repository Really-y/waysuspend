#!/usr/bin/env python3
"""
waysuspend benchmarks: xsuspender 1.x (X11-only predecessor) vs waysuspend, on X11 and Wayland.

    cargo build --release --bins --examples
    bench/run_benchmarks.py --build target/release --upstream UPSTREAM_1.x_BINARY \
                            [--c2 C_2.0_BINARY] [--out results.json]

Measures, per (implementation, session) pair:
  * idle cost   - context switches (wake-ups) and CPU time per minute, RSS
  * latency     - focus lost -> process stopped; focus regained -> resumed
  * throughput  - daemon CPU time per focus-change event
  * savings     - CPU time a busy, unfocused app burns in 10 s

Uses the headless compositors from tests/integration.py.
"""

import argparse
import json
import os
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tests"))
import integration as it  # noqa: E402

def _idle_poll(impl, comp_cls, seconds):
    """Idle cost without WAYSUSPEND_POWER pinning (sysfs polling, no UPower)"""
    def run(comp, tmp):
        comp.open_window("app1", "App 1")
        time.sleep(0.5)
        env_backup = dict(comp.env)
        d = impl.start(comp, IDLE_CONFIG, tmp, pin_power=False)
        comp.env = env_backup
        if d.poll() is not None:
            return {"crashed": True, "exit": d.returncode}
        _, ctx0, _ = proc_stats(d.pid)
        ns0 = precise_cpu(d.pid)
        time.sleep(seconds)
        _, ctx1, rss = proc_stats(d.pid)
        ns1 = precise_cpu(d.pid)
        d.send_signal(signal.SIGTERM)
        d.wait(10)
        per_min = 60.0 / seconds
        return {"wakeups_per_min": round((ctx1 - ctx0) * per_min, 1),
                "cpu_ms_per_min": round((ns1 - ns0) * 1000 * per_min, 2), "rss_kb": rss}
    return with_session(comp_cls, run)

CLK_TCK = os.sysconf("SC_CLK_TCK")

IDLE_CONFIG = """
[Default]
only_on_battery = false
[Nothing]
match_wm_class_contains = matches-no-window
"""

ACTIVE_CONFIG = """
[Default]
suspend_delay = 1
resume_every = 0
only_on_battery = false
[Victim]
match_app_id_contains = xsusvictim
match_wm_class_contains = xsusvictim
suspend_subtree_pattern = .
"""


def proc_stats(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    cpu = (int(fields[11]) + int(fields[12])) / CLK_TCK
    status = dict(line.split(":", 1) for line in open(f"/proc/{pid}/status") if ":" in line)
    ctx = int(status["voluntary_ctxt_switches"]) + int(status["nonvoluntary_ctxt_switches"])
    rss_kb = int(status["VmRSS"].split()[0])
    return cpu, ctx, rss_kb


def precise_cpu(pid):
    # schedstat: ns on CPU; finer than clock ticks
    with open(f"/proc/{pid}/schedstat") as f:
        return int(f.read().split()[0]) / 1e9


class Impl:
    def __init__(self, name, binary, upstream):
        self.name, self.binary, self.upstream = name, binary, upstream

    def start(self, comp, config, tmp, pin_power=True):
        env = dict(comp.env)
        if self.upstream:
            # Upstream xsuspender only reads $XDG_CONFIG_HOME/xsuspender.conf, needs X11
            cfgdir = os.path.join(tmp, "cfg")
            os.makedirs(cfgdir, exist_ok=True)
            with open(os.path.join(cfgdir, "xsuspender.conf"), "w") as f:
                # Upstream rejects the new match_app_id_contains key
                f.write("\n".join(l for l in config.splitlines()
                                   if not l.startswith("match_app_id_contains")))
            env["XDG_CONFIG_HOME"] = cfgdir
            if hasattr(comp, "xenv") and "WAYLAND_DISPLAY" not in comp.env:
                env["DISPLAY"] = comp.xenv["DISPLAY"]
            cmd = [self.binary]
        else:
            conf = os.path.join(tmp, "x.conf")
            with open(conf, "w") as f:
                f.write(config)
            cmd = [self.binary, "-c", conf]
            if comp.backend:
                cmd += ["-b", comp.backend]
        if pin_power:
            env["WAYSUSPEND_POWER"] = "ac"
        log = open(os.path.join(tmp, f"{self.name}.log"), "w")
        p = subprocess.Popen(cmd, env=env, stdout=log, stderr=subprocess.STDOUT)
        time.sleep(1.5)
        return p


def with_session(comp_cls, fn):
    tmp = tempfile.mkdtemp(prefix="xsus-bench-")
    comp = comp_cls(tmp)
    comp.start()
    try:
        return fn(comp, tmp)
    finally:
        comp.stop()
        shutil.rmtree(tmp, ignore_errors=True)


def focus(comp, window):
    """Give focus to a window object returned by open_window"""
    if isinstance(comp, it.Sway) and not isinstance(comp, it.SwayXWayland):
        subprocess.run(["swaymsg", f"[pid={window.pid}] focus"], env=comp.env,
                       capture_output=True)
    else:
        env = getattr(comp, "xenv", comp.env)
        wid = subprocess.run(["xdotool", "search", "--sync", "--pid", str(window.pid)],
                             env=env, capture_output=True, text=True).stdout.split()
        subprocess.run(["xdotool", "windowactivate", wid[-1]], env=env, capture_output=True)


def bench_idle(impl, comp_cls, seconds):
    def run(comp, tmp):
        comp.open_window("app1", "App 1")
        comp.open_window("app2", "App 2")
        time.sleep(0.5)
        d = impl.start(comp, IDLE_CONFIG, tmp)
        if d.poll() is not None:
            return {"crashed": True, "exit": d.returncode}
        cpu0, ctx0, _ = proc_stats(d.pid)
        ns0 = precise_cpu(d.pid)
        time.sleep(seconds)
        if d.poll() is not None:
            return {"crashed": True, "exit": d.returncode}
        cpu1, ctx1, rss = proc_stats(d.pid)
        ns1 = precise_cpu(d.pid)
        d.send_signal(signal.SIGTERM)
        d.wait(10)
        per_min = 60.0 / seconds
        return {"wakeups_per_min": round((ctx1 - ctx0) * per_min, 1),
                "cpu_ms_per_min": round((ns1 - ns0) * 1000 * per_min, 2),
                "rss_kb": rss}
    return with_session(comp_cls, run)


def bench_latency(impl, comp_cls, rounds):
    def run(comp, tmp):
        victim = comp.open_window("xsusvictim", "Victim", busy=True)
        work = comp.work_pid(victim)
        other = comp.open_window("other", "Other")
        time.sleep(0.5)
        d = impl.start(comp, ACTIVE_CONFIG, tmp)
        if d.poll() is not None:
            return {"crashed": True, "exit": d.returncode}
        stop_lat, resume_lat = [], []
        for _ in range(rounds):
            focus(comp, victim)
            if not it.wait_for(lambda: it.proc_state(work) not in ("T", None), 5, 0.001):
                return {"error": "victim not resumed"}
            time.sleep(0.3)
            t0 = time.monotonic()
            focus(comp, other)
            if not it.wait_for(lambda: it.proc_state(work) == "T", 6, 0.001):
                return {"error": "victim not suspended"}
            stop_lat.append(time.monotonic() - t0)
            time.sleep(0.2)
            t0 = time.monotonic()
            focus(comp, victim)
            if not it.wait_for(lambda: it.proc_state(work) not in ("T", None), 5, 0.0005):
                return {"error": "victim not resumed"}
            resume_lat.append(time.monotonic() - t0)
            time.sleep(0.2)
        d.send_signal(signal.SIGTERM)
        d.wait(10)
        q = lambda xs, p: sorted(xs)[min(len(xs) - 1, int(p * len(xs)))]
        return {"suspend_delay_s": 1,
                "stop_median_ms": round(statistics.median(stop_lat) * 1000),
                "stop_p95_ms": round(q(stop_lat, .95) * 1000),
                "stop_spread_ms": round((max(stop_lat) - min(stop_lat)) * 1000),
                "resume_median_ms": round(statistics.median(resume_lat) * 1000, 1),
                "resume_p95_ms": round(q(resume_lat, .95) * 1000, 1)}
    return with_session(comp_cls, run)


def bench_throughput(impl, comp_cls, events):
    def run(comp, tmp):
        a = comp.open_window("appa", "A")
        b = comp.open_window("appb", "B")
        time.sleep(0.5)
        d = impl.start(comp, ACTIVE_CONFIG, tmp)
        if d.poll() is not None:
            return {"crashed": True, "exit": d.returncode}
        ns0 = precise_cpu(d.pid)
        if isinstance(comp, it.Sway) and not isinstance(comp, it.SwayXWayland):
            cmds = ";".join(f"[pid={w.pid}] focus" for _ in range(events // 2) for w in (a, b))
            subprocess.run(["swaymsg", cmds], env=comp.env, capture_output=True)
        else:
            env = getattr(comp, "xenv", comp.env)
            ids = []
            for w in (a, b):
                ids.append(subprocess.run(["xdotool", "search", "--sync", "--pid", str(w.pid)],
                                          env=env, capture_output=True, text=True).stdout.split()[-1])
            script = " ".join(f"windowactivate {ids[i % 2]}" for i in range(events))
            subprocess.run(["xdotool"] + script.split(), env=env, capture_output=True)
        time.sleep(1.0)
        ns1 = precise_cpu(d.pid)
        d.send_signal(signal.SIGTERM)
        d.wait(10)
        return {"events": events, "cpu_us_per_event": round((ns1 - ns0) * 1e6 / events, 1)}
    return with_session(comp_cls, run)


def bench_savings(impl, comp_cls, seconds):
    def run(comp, tmp):
        victim = comp.open_window("xsusvictim", "Victim", busy=True)
        work = comp.work_pid(victim)
        time.sleep(0.5)
        d = impl.start(comp, ACTIVE_CONFIG, tmp) if impl else None
        crashed = bool(d and d.poll() is not None)
        comp.open_window("other", "Other")       # victim loses focus
        # Whole-process CPU (all threads): utime + stime
        c0 = proc_stats(work)[0]
        time.sleep(seconds)
        used = proc_stats(work)[0] - c0
        if d and d.poll() is None:
            d.send_signal(signal.SIGTERM)
            d.wait(10)
        return {"victim_cpu_s": round(used, 2), "seconds": seconds, "daemon_crashed": crashed}
    return with_session(comp_cls, run)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--build", required=True)
    ap.add_argument("--upstream", required=True)
    ap.add_argument("--c2", help="waysuspend 2.0 (C) binary, for a three-way comparison")
    ap.add_argument("--out", default="bench-results.json")
    ap.add_argument("--quick", action="store_true")
    args = ap.parse_args()
    it.BUILD = os.path.abspath(args.build)

    new = Impl("rust-3.0", it.BIN(), False)
    old = Impl("upstream-1.1", os.path.abspath(args.upstream), True)
    c2 = Impl("c-2.0", os.path.abspath(args.c2), False) if args.c2 else None
    mine = [c2, new] if c2 else [new]
    idle_s = 10 if args.quick else 30
    rounds = 5 if args.quick else 15

    sessions = [("X11", it.X11), ("sway", it.Sway), ("sway+wlr", it.SwayWlr),
                ("labwc", it.Labwc), ("KWin", it.KWin)]
    results = {}

    def record(section, label, value):
        results.setdefault(section, {})[label] = value
        print(f"{section:10} {label:28} {json.dumps(value)}", flush=True)

    for sess, cls in sessions:
        impls = [old] + mine if sess in ("X11", "sway") else mine
        for impl in impls:
            label = f"{impl.name} @ {sess}"
            record("idle", label, bench_idle(impl, cls, idle_s))
    for impl in [old] + mine:
        sess, cls = ("X11", it.X11) if impl is old else ("sway", it.Sway)
        record("idle-polling", f"{impl.name} @ {sess}", _idle_poll(impl, cls, 60 if not args.quick else 20))
    for sess, cls in [("X11", it.X11), ("sway", it.Sway)]:
        for impl in ([old] + mine if sess == "X11" else mine):
            record("latency", f"{impl.name} @ {sess}", bench_latency(impl, cls, rounds))
    for sess, cls in [("X11", it.X11), ("sway", it.Sway)]:
        for impl in ([old] + mine if sess == "X11" else mine):
            record("throughput", f"{impl.name} @ {sess}",
                   bench_throughput(impl, cls, 200 if sess == "X11" else 2000))
    for sess, cls in [("sway", it.Sway), ("labwc", it.Labwc), ("KWin", it.KWin)]:
        record("savings", f"no daemon @ {sess}", bench_savings(None, cls, 10))
        if sess == "sway":
            record("savings", f"upstream @ {sess}", bench_savings(old, cls, 10))
        for impl in mine:
            record("savings", f"{impl.name} @ {sess}", bench_savings(impl, cls, 10))

    with open(args.out, "w") as f:
        json.dump(results, f, indent=2)
    print("wrote", args.out)


if __name__ == "__main__":
    main()
