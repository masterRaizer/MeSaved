//! Process helpers shared by both editions.

use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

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
        let _ = Command::new("kill").args(["-TERM", &format!("-{pid}")]).output();
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !process_alive(pid) {
                return;
            }
        }
        let _ = Command::new("kill").args(["-KILL", &format!("-{pid}")]).output();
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
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}
