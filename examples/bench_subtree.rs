//! Benchmark: signalling a process subtree (suspend_subtree_pattern).
//! Upstream 1.x forked `pgrep -fP <pid> <pattern>` recursively (reproduced
//! below); this version scans /proc once (waysuspend::proc).
//!
//!   bench_subtree [N_CHILDREN] [ITERATIONS]   -> JSON line

use std::process::{Command, Stdio};
use std::time::Instant;

use waysuspend::proc;

fn upstream_kill_recursive(pid: &str, sig: i32, pattern: &str) {
    let out = Command::new("pgrep")
        .args(["-fP", pid, pattern])
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return };
    for child in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        if let Ok(p) = child.parse::<i32>() {
            unsafe { libc::kill(p, sig) };
            upstream_kill_recursive(child, sig, pattern);
        }
    }
}

fn upstream_kill_subtree(pid: i32, sig: i32, pattern: &str) {
    unsafe { libc::kill(pid, sig) };
    upstream_kill_recursive(&pid.to_string(), sig, pattern);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(10);
    let iters: u32 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(20);
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("WAYSUSPEND_STATE_DIR", dir.path());

    // Browser-like tree: root with n children, each with one grandchild
    let script = format!("for i in $(seq {n}); do sh -c 'sleep 600 & wait' & done; wait");
    let mut root = Command::new("sh").args(["-c", &script]).spawn().unwrap();
    let pid = root.id() as i32;
    std::thread::sleep(std::time::Duration::from_millis(300 + 5 * n as u64));
    let re = regex::Regex::new("sleep|sh").unwrap();
    let procs = proc::subtree(pid, &re).len() + 1;

    let t = Instant::now();
    for _ in 0..iters {
        upstream_kill_subtree(pid, libc::SIGSTOP, "sleep|sh");
        upstream_kill_subtree(pid, libc::SIGCONT, "sleep|sh");
    }
    let upstream = t.elapsed().as_secs_f64() * 1000.0 / (iters * 2) as f64;

    let p = proc::Proc::new(pid);
    let t = Instant::now();
    for _ in 0..iters {
        p.signal(libc::SIGSTOP);
        proc::signal_subtree(pid, libc::SIGSTOP, Some(&re));
        proc::signal_subtree(pid, libc::SIGCONT, Some(&re));
        p.signal(libc::SIGCONT);
    }
    let new = t.elapsed().as_secs_f64() * 1000.0 / (iters * 2) as f64;

    println!(
        r#"{{"children": {n}, "processes": {procs}, "upstream_ms": {upstream:.3}, "new_ms": {new:.3}}}"#
    );
    for p in proc::subtree(pid, &regex::Regex::new(".").unwrap()) {
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
    let _ = root.kill();
    let _ = root.wait();
}
