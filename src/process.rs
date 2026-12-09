//! Process helpers shared by both editions.

#[cfg(any(windows, test))]
use std::process::Command;

/// Windows: do not flash a console window for helper commands.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Close a browser and all of its child processes. Tries a graceful close
/// first so the profile is saved cleanly.
pub fn terminate_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let graceful = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T"]).creation_flags(CREATE_NO_WINDOW).output();
        log::debug!("taskkill (graceful) {pid}: {:?}", graceful.as_ref().map(|o| o.status));
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !process_alive(pid) {
                return;
            }
        }
        let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(CREATE_NO_WINDOW).output();
    }
    #[cfg(unix)]
    {
        if pid <= 1 {
            return;
        }
        signal_tree(pid, libc::SIGTERM);
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !process_alive(pid) {
                return;
            }
        }
        signal_tree(pid, libc::SIGKILL);
    }
}

/// Signal the process group led by `pid` (browsers are started as group
/// leaders), or just the process when it leads no group. Uses the system
/// call directly: the `kill` command's parsing of negative ids differs
/// between implementations and must not be trusted with a group id.
#[cfg(unix)]
fn signal_tree(pid: u32, signal: libc::c_int) {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return };
    if pid <= 1 {
        return;
    }
    // SAFETY: plain system calls with validated, positive process ids.
    unsafe {
        if libc::getpgid(pid) == pid {
            libc::kill(-pid, signal);
        } else {
            libc::kill(pid, signal);
        }
    }
}

/// True while a process with this id exists.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain Win32 handle query; the handle is closed before returning.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    // An exited child that was not reaped yet still "exists": not alive.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit(')').next().map(|rest| !rest.trim_start().starts_with('Z')).unwrap_or(true),
        Err(_) => true,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn terminate_tree_stops_only_the_given_group() {
        let mut child = Command::new("sh").args(["-c", "sleep 30 & sleep 30"]).process_group(0).spawn().unwrap();
        let pid = child.id();
        assert!(process_alive(pid));
        assert!(process_alive(std::process::id()));
        let started = std::time::Instant::now();
        terminate_tree(pid);
        assert!(!process_alive(pid), "the group leader is gone");
        assert!(started.elapsed() < std::time::Duration::from_secs(4), "a graceful stop is enough");
        let _ = child.wait();
        // This test process (another group) is untouched, and bogus ids are ignored.
        assert!(process_alive(std::process::id()));
        terminate_tree(0);
        terminate_tree(1);
        assert!(!process_alive(0));
        assert!(!process_alive(u32::MAX));
    }
}
