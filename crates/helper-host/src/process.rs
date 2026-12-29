//! Safe process-group spawning and descendant cleanup for external helpers.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

const TERM_WAIT: Duration = Duration::from_millis(200);
const POLL_STEP: Duration = Duration::from_millis(10);

/// Configure `cmd` so its child process owns a dedicated process group on Unix
/// (allowing descendant workers to be terminated together) and hides its console on Windows.
pub(crate) fn configure_child(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window per helper.
        cmd.creation_flags(0x0800_0000);
    }
}

#[cfg(unix)]
fn pgid_pid(pgid: u32) -> Option<rustix::process::Pid> {
    let raw = i32::try_from(pgid).ok().filter(|v| *v > 0)?;
    rustix::process::Pid::from_raw(raw)
}

#[cfg(unix)]
pub(crate) fn process_group_alive(pgid: u32) -> bool {
    pgid_pid(pgid).is_some_and(|pid| rustix::process::test_kill_process_group(pid).is_ok())
}

#[cfg(unix)]
fn signal_pgid(pgid: u32, sig: rustix::process::Signal) {
    if let Some(pid) = pgid_pid(pgid) {
        let _ = rustix::process::kill_process_group(pid, sig);
    }
}

/// Terminate an entire helper process group without holding its [`Child`] handle.
/// Used by `Helper::stop()` when another thread is currently blocked reading from the helper.
#[cfg(unix)]
pub(crate) fn terminate_pgid_only(pgid: u32) {
    if pgid == 0 || !process_group_alive(pgid) {
        return;
    }
    signal_pgid(pgid, rustix::process::Signal::TERM);
    let deadline = Instant::now() + TERM_WAIT;
    while process_group_alive(pgid) && Instant::now() < deadline {
        std::thread::sleep(POLL_STEP);
    }
    if process_group_alive(pgid) {
        signal_pgid(pgid, rustix::process::Signal::KILL);
    }
}

#[cfg(not(unix))]
pub(crate) fn terminate_pgid_only(_pgid: u32) {}

/// Wait briefly for `child` to exit gracefully, then terminate both the helper and any
/// descendants remaining in its process group (`pgid`).
pub(crate) fn terminate_tree(child: &mut Child, pgid: u32, graceful_wait: Duration) {
    let mut leader_reaped = wait_for_exit(child, graceful_wait);

    #[cfg(unix)]
    {
        if pgid != 0 {
            // Send SIGTERM to the group before reaping the leader so the PGID cannot be reused.
            let mut sent_term = false;
            if !leader_reaped {
                signal_pgid(pgid, rustix::process::Signal::TERM);
                sent_term = true;
                leader_reaped = wait_for_exit(child, TERM_WAIT);
            }
            if !leader_reaped {
                signal_pgid(pgid, rustix::process::Signal::KILL);
                let _ = child.kill();
                let _ = child.wait();
            }
            // The leader is now reaped: `test_kill_process_group` accurately detects survivors.
            if process_group_alive(pgid) {
                if !sent_term {
                    signal_pgid(pgid, rustix::process::Signal::TERM);
                    let deadline = Instant::now() + TERM_WAIT;
                    while process_group_alive(pgid) && Instant::now() < deadline {
                        std::thread::sleep(POLL_STEP);
                    }
                }
                if process_group_alive(pgid) {
                    signal_pgid(pgid, rustix::process::Signal::KILL);
                }
            }
            return;
        }
    }

    #[cfg(not(unix))]
    let _ = pgid;

    if !leader_reaped {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn wait_for_exit(child: &mut Child, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_STEP),
            Ok(None) => return false,
        }
    }
}
