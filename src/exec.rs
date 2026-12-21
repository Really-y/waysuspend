//! exec_suspend / exec_resume scripts.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::proc;

/// Hard limit after which a script (and its process group) is killed.
pub const TIMEOUT: Duration = Duration::from_secs(20);

pub struct ScriptEnv {
    pub pid: i32,
    pub window_id: u64,
    pub wm_name: String,
    pub app_id: String,
    pub backend: &'static str,
}

/// Run `sh -c script` with the window's details in the environment (on top
/// of ours: scripts need HOME, DBUS_SESSION_BUS_ADDRESS, ...). Returns the
/// exit status; -1 on failure to run, signal or timeout.
pub fn run(script: &str, env: &ScriptEnv) -> i32 {
    if proc::DRY_RUN.load(std::sync::atomic::Ordering::Relaxed) {
        log::info!("[dry-run] exec (PID={}): {script}", env.pid);
        return 0;
    }
    let wid = format!("{:#x}", env.window_id);
    log::debug!("Exec {wid} ({}): {script}", env.pid);
    let child = Command::new("sh")
        .args(["-c", script])
        .env("PID", env.pid.to_string())
        .env("XID", &wid) // Back-compat name
        .env("WINDOW_ID", &wid)
        .env("WM_NAME", &env.wm_name)
        .env("APP_ID", &env.app_id)
        .env("WAYSUSPEND_BACKEND", env.backend)
        .env("XSUSPENDER_BACKEND", env.backend) // Scripts written for xsuspender
        .env("LC_ALL", "C") // Speeds up locale-aware shell utils
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0) // So the whole script can be killed on timeout
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            log::warn!("Unexpected subprocess execution error: {e}");
            return -1;
        }
    };
    let deadline = Instant::now() + TIMEOUT;
    let mut nap = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(50));
            }
            Ok(None) => {
                log::warn!(
                    "Script exceeded {} s timeout; killing it: {script}",
                    TIMEOUT.as_secs()
                );
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                break -1;
            }
            Err(_) => break -1,
        }
    };
    log::debug!("Exit status: {status}");
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_status() {
        let env = ScriptEnv {
            pid: 42,
            window_id: 0x1a,
            wm_name: "T".into(),
            app_id: "a".into(),
            backend: "x",
        };
        assert_eq!(run("exit 3", &env), 3);
        assert_eq!(
            run(
                r#"[ "$PID" = 42 ] && [ "$WINDOW_ID" = 0x1a ] && [ "$XID" = 0x1a ] \
                         && [ "$APP_ID" = a ] && [ -n "$HOME$PATH" ]"#,
                &env
            ),
            0
        );
    }
}
