//! Per-application CPU and GPU usage, sampled on demand for
//! `waysuspend --list-windows` (never by the daemon: it must stay wake-up free).
//!
//! GPU time comes from DRM fdinfo (`/proc/<pid>/fdinfo/<fd>`: `drm-client-id`,
//! `drm-engine-<name>: <ns> ns`), provided by amdgpu, i915, xe, msm, panfrost,
//! v3d, ... Drivers that don't expose it (e.g. NVIDIA's proprietary one) yield None.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::proc;

/// Cumulative counters of a set of processes at one instant.
#[derive(Default, Debug, Clone)]
pub struct Snapshot {
    /// CPU time in clock ticks (utime + stime).
    pub cpu_ticks: u64,
    /// GPU busy time per engine name, in ns; None if no DRM client with engine stats.
    pub gpu_ns: Option<HashMap<String, u64>>,
}

fn cpu_ticks(pid: i32) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    let Some((_, rest)) = text.rsplit_once(')') else {
        return 0;
    };
    let f: Vec<&str> = rest.split_whitespace().collect();
    // Fields 14 (utime) and 15 (stime) -> indices 11, 12 after "(comm)"
    let get = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    get(11) + get(12)
}

/// Parse one fdinfo file: (drm-client-id, engine -> ns), if it's a DRM client.
pub fn parse_fdinfo(text: &str) -> Option<(u64, HashMap<String, u64>)> {
    let mut client = None;
    let mut engines = HashMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if key == "drm-client-id" {
            client = value.parse::<u64>().ok();
        } else if let Some(engine) = key.strip_prefix("drm-engine-") {
            // "drm-engine-capacity-<name>" is a count, not a time
            if engine.starts_with("capacity-") {
                continue;
            }
            if let Some(ns) = value
                .strip_suffix("ns")
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                engines.insert(engine.to_owned(), ns);
            }
        }
    }
    client.filter(|_| !engines.is_empty()).map(|c| (c, engines))
}

/// Snapshot the counters of `pids`. DRM clients shared between processes
/// (dup'ed or inherited fds) are counted once, by drm-client-id.
pub fn snapshot(pids: &[i32]) -> Snapshot {
    let mut snap = Snapshot::default();
    let mut seen_clients = HashSet::new();
    let mut gpu: HashMap<String, u64> = HashMap::new();
    let mut any_gpu = false;
    for &pid in pids {
        snap.cpu_ticks += cpu_ticks(pid);
        let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) else {
            continue;
        };
        for entry in dir.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some((client, engines)) = parse_fdinfo(&text) {
                if seen_clients.insert(client) {
                    any_gpu = true;
                    for (engine, ns) in engines {
                        *gpu.entry(engine).or_default() += ns;
                    }
                }
            }
        }
    }
    snap.gpu_ns = any_gpu.then_some(gpu);
    snap
}

/// Usage over an interval, in percent. GPU is the busiest engine's share.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    pub cpu: f64,
    pub gpu: Option<f64>,
}

pub fn usage(before: &Snapshot, after: &Snapshot, elapsed: Duration) -> Usage {
    let secs = elapsed.as_secs_f64().max(1e-6);
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let cpu = after.cpu_ticks.saturating_sub(before.cpu_ticks) as f64 / tck / secs * 100.0;
    let gpu = match (&before.gpu_ns, &after.gpu_ns) {
        (Some(b), Some(a)) => Some(
            a.iter()
                .map(|(engine, ns)| {
                    ns.saturating_sub(*b.get(engine).unwrap_or(&0)) as f64 / 1e9 / secs * 100.0
                })
                .fold(0.0, f64::max)
                .min(100.0),
        ),
        _ => None,
    };
    Usage { cpu, gpu }
}

/// The process of a window plus all its descendants (browsers render and
/// use the GPU in child processes).
pub fn process_family(pid: i32) -> Vec<i32> {
    if pid <= 0 {
        return Vec::new();
    }
    let any = regex::Regex::new("").unwrap();
    let mut pids = vec![pid];
    pids.extend(proc::subtree(pid, &any));
    pids
}

/// Measure CPU/GPU usage of several process families over `interval`.
pub fn measure(families: &[Vec<i32>], interval: Duration) -> Vec<Usage> {
    let before: Vec<Snapshot> = families.iter().map(|f| snapshot(f)).collect();
    let t0 = Instant::now();
    std::thread::sleep(interval);
    let after: Vec<Snapshot> = families.iter().map(|f| snapshot(f)).collect();
    let elapsed = t0.elapsed();
    before
        .iter()
        .zip(&after)
        .map(|(b, a)| usage(b, a, elapsed))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMDGPU: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t26\nino:\t1033\n\
        drm-driver:\tamdgpu\ndrm-client-id:\t42\ndrm-pdev:\t0000:03:00.0\n\
        drm-memory-vram:\t1024 KiB\ndrm-engine-gfx:\t2000000000 ns\n\
        drm-engine-compute:\t0 ns\ndrm-engine-capacity-gfx:\t1\n";

    #[test]
    fn parses_drm_fdinfo() {
        let (client, engines) = parse_fdinfo(AMDGPU).unwrap();
        assert_eq!(client, 42);
        assert_eq!(engines["gfx"], 2_000_000_000);
        assert_eq!(engines["compute"], 0);
        assert!(!engines.contains_key("capacity-gfx"));
        // Non-DRM fds and DRM fds without engine stats are ignored
        assert!(parse_fdinfo("pos:\t0\nflags:\t02\n").is_none());
        assert!(parse_fdinfo("drm-driver:\tnvidia\ndrm-client-id:\t7\n").is_none());
    }

    #[test]
    fn computes_busiest_engine_share() {
        let b = Snapshot {
            cpu_ticks: 0,
            gpu_ns: Some(HashMap::from([("gfx".into(), 0), ("video".into(), 0)])),
        };
        let a = Snapshot {
            cpu_ticks: 0,
            gpu_ns: Some(HashMap::from([
                ("gfx".into(), 250_000_000),
                ("video".into(), 500_000_000),
            ])),
        };
        let u = usage(&b, &a, Duration::from_secs(1));
        assert!((u.gpu.unwrap() - 50.0).abs() < 1e-6);
        assert!(usage(
            &Snapshot::default(),
            &Snapshot::default(),
            Duration::from_secs(1)
        )
        .gpu
        .is_none());
    }

    #[test]
    fn measures_cpu_of_busy_process_family() {
        // Parent sleeps; a child burns CPU: the family total must show it
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sh -c 'while :; do :; done' & wait"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let fam = process_family(child.id() as i32);
        assert!(fam.len() >= 2);
        let u = measure(std::slice::from_ref(&fam), Duration::from_millis(500));
        assert!(u[0].cpu > 50.0, "cpu = {}", u[0].cpu);
        assert!(u[0].gpu.is_none()); // No GPU in a test environment / not a DRM client
        for p in fam {
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
        let _ = child.wait();
    }
}
