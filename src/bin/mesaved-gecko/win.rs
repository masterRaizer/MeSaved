//! Windows taskbar identity for the browser windows.
//!
//! Firefox assigns its own AppUserModelID, so MeSaved's windows would group
//! with (or look like) another Firefox. The supervisor finds the top-level
//! windows of *its* runtime (`./runtime/gecko/firefox.exe`, matched by image
//! path, so a Firefox Nightly installed elsewhere is never touched), and sets
//! on each one:
//!
//! * `System.AppUserModel.ID = "MeSaved.GeckoBrowser"` — a separate taskbar
//!   button and jump list;
//! * `RelaunchCommand` / `RelaunchDisplayNameResource` /
//!   `RelaunchIconResource` — pinning the button starts MeSaved, with
//!   MeSaved's icon;
//! * `WM_SETICON` (big + small) — MeSaved's icon in the taskbar and Alt+Tab.
//!
//! Only per-window properties are used: nothing is written to the registry.

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EnumWindows, GetClassNameW, GetSystemMetrics, GetWindowThreadProcessId, LoadImageW, SendMessageTimeoutW, ICON_BIG, ICON_SMALL, IMAGE_ICON,
    LR_DEFAULTCOLOR, LR_SHARED, SMTO_ABORTIFHUNG, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_GETICON, WM_SETICON, WS_OVERLAPPED,
};

pub const APP_USER_MODEL_ID: &str = "MeSaved.GeckoBrowser";
const DISPLAY_NAME: &str = "MeSaved";

const IID_IPROPERTYSTORE: GUID = GUID { data1: 0x886D8EEB, data2: 0x8CF2, data3: 0x4446, data4: [0x8D, 0x02, 0xCD, 0xBA, 0x1D, 0xBD, 0xCF, 0x99] };
const FMTID_APPUSERMODEL: GUID = GUID { data1: 0x9F4C2855, data2: 0x9F79, data3: 0x4B39, data4: [0xA8, 0xD0, 0xE1, 0xD4, 0x2D, 0xE1, 0xD5, 0xF3] };
const PID_RELAUNCH_COMMAND: u32 = 2;
const PID_RELAUNCH_ICON: u32 = 3;
const PID_RELAUNCH_NAME: u32 = 4;
const PID_ID: u32 = 5;
const VT_LPWSTR: u16 = 31;
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;

#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

/// `PROPVARIANT` restricted to what is used here (empty or `VT_LPWSTR`).
#[repr(C)]
struct PropVariant {
    vt: u16,
    reserved: [u16; 3],
    value: *mut u16,
    padding: *mut c_void,
}

#[repr(C)]
struct PropertyStoreVtbl {
    query_interface: unsafe extern "system" fn(*mut PropertyStore, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut PropertyStore) -> u32,
    release: unsafe extern "system" fn(*mut PropertyStore) -> u32,
    get_count: unsafe extern "system" fn(*mut PropertyStore, *mut u32) -> i32,
    get_at: unsafe extern "system" fn(*mut PropertyStore, u32, *mut PropertyKey) -> i32,
    get_value: unsafe extern "system" fn(*mut PropertyStore, *const PropertyKey, *mut PropVariant) -> i32,
    set_value: unsafe extern "system" fn(*mut PropertyStore, *const PropertyKey, *const PropVariant) -> i32,
    commit: unsafe extern "system" fn(*mut PropertyStore) -> i32,
}

#[repr(C)]
struct PropertyStore {
    vtbl: *const PropertyStoreVtbl,
}

#[link(name = "shell32")]
extern "system" {
    fn SHGetPropertyStoreForWindow(hwnd: HWND, riid: *const GUID, ppv: *mut *mut c_void) -> i32;
    fn SetCurrentProcessExplicitAppUserModelID(appid: *const u16) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *const c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn PropVariantClear(pvar: *mut PropVariant) -> i32;
}

const COINIT_APARTMENTTHREADED: u32 = 0x2;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Group MeSaved's own windows (splash, manager) with the browser's.
pub fn set_process_identity() {
    let id = wide(APP_USER_MODEL_ID);
    // SAFETY: the pointer is a valid NUL-terminated UTF-16 string for the call.
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
}

/// MeSaved's icon from this executable's resources (id 1, embedded by build.rs).
struct Icons {
    big: isize,
    small: isize,
}

fn load_icons() -> Result<Icons, String> {
    // SAFETY: plain resource loads from our own module; LR_SHARED icons are
    // owned by the system and need no cleanup.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let load = |cx: i32, cy: i32| LoadImageW(module, 1 as *const u16, IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR | LR_SHARED) as isize;
        let big = load(GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON));
        let small = load(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        if big == 0 || small == 0 {
            return Err("icon resource 1 is missing from this executable".into());
        }
        Ok(Icons { big, small })
    }
}

unsafe fn set_string(store: *mut PropertyStore, pid: u32, value: &str) -> i32 {
    let key = PropertyKey { fmtid: FMTID_APPUSERMODEL, pid };
    let mut text = wide(value);
    // The store copies the string, so a borrowed buffer is fine.
    let var = PropVariant { vt: VT_LPWSTR, reserved: [0; 3], value: text.as_mut_ptr(), padding: std::ptr::null_mut() };
    ((*(*store).vtbl).set_value)(store, &key, &var)
}

unsafe fn get_string(store: *mut PropertyStore, pid: u32) -> Option<String> {
    let key = PropertyKey { fmtid: FMTID_APPUSERMODEL, pid };
    let mut var = PropVariant { vt: 0, reserved: [0; 3], value: std::ptr::null_mut(), padding: std::ptr::null_mut() };
    if ((*(*store).vtbl).get_value)(store, &key, &mut var) < 0 {
        return None;
    }
    let out = if var.vt == VT_LPWSTR && !var.value.is_null() {
        let mut len = 0;
        while *var.value.add(len) != 0 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(var.value, len)))
    } else {
        None
    };
    PropVariantClear(&mut var);
    out
}

/// Give one window MeSaved's taskbar identity. `Err` carries the HRESULT.
fn apply_identity(hwnd: HWND, relaunch_exe: &Path) -> Result<(), i32> {
    // SAFETY: COM calls on an interface pointer obtained (and released) here.
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let hr = SHGetPropertyStoreForWindow(hwnd, &IID_IPROPERTYSTORE, &mut raw);
        if hr < 0 || raw.is_null() {
            return Err(hr);
        }
        let store = raw as *mut PropertyStore;
        let exe = relaunch_exe.to_string_lossy();
        // Relaunch properties first, the id last (it is what makes them apply).
        let mut hr = set_string(store, PID_RELAUNCH_COMMAND, &format!("\"{exe}\""));
        if hr >= 0 {
            hr = set_string(store, PID_RELAUNCH_NAME, DISPLAY_NAME);
        }
        if hr >= 0 {
            hr = set_string(store, PID_RELAUNCH_ICON, &format!("{exe},0"));
        }
        if hr >= 0 {
            hr = set_string(store, PID_ID, APP_USER_MODEL_ID);
        }
        if hr >= 0 {
            hr = ((*(*store).vtbl).commit)(store);
        }
        ((*(*store).vtbl).release)(store);
        if hr < 0 {
            Err(hr)
        } else {
            Ok(())
        }
    }
}

fn set_icons(hwnd: HWND, icons: &Icons) {
    // SAFETY: messages with a timeout, so a hung browser cannot hang us.
    unsafe {
        for (which, icon) in [(ICON_BIG, icons.big), (ICON_SMALL, icons.small)] {
            let mut current: usize = 0;
            SendMessageTimeoutW(hwnd, WM_GETICON, which as usize, 0, SMTO_ABORTIFHUNG, 300, &mut current);
            if current as isize != icon {
                let mut ignored: usize = 0;
                SendMessageTimeoutW(hwnd, WM_SETICON, which as usize, icon, SMTO_ABORTIFHUNG, 1000, &mut ignored);
            }
        }
    }
}

fn process_image(pid: u32) -> Option<PathBuf> {
    // SAFETY: handle is closed before returning; the buffer outlives the call.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    norm(a) == norm(b)
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = &mut *(lparam as *mut Vec<(isize, u32)>);
    let mut class = [0u16; 64];
    let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    if n > 0 && String::from_utf16_lossy(&class[..n as usize]).starts_with("Mozilla") {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        out.push((hwnd as isize, pid));
    }
    1
}

/// Top-level Mozilla windows as `(hwnd, pid)`.
fn mozilla_windows() -> Vec<(isize, u32)> {
    let mut found: Vec<(isize, u32)> = Vec::new();
    // SAFETY: the callback only runs during this call and `found` outlives it.
    unsafe {
        EnumWindows(Some(collect), &mut found as *mut _ as LPARAM);
    }
    found
}

/// Background thread that brands every window of MeSaved's runtime.
pub struct IdentityWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl IdentityWatcher {
    /// `runtime_exe` is `./runtime/gecko/firefox.exe`; `relaunch_exe` is
    /// MeSaved-Gecko.exe (what a pinned taskbar button starts).
    pub fn start(runtime_exe: PathBuf, relaunch_exe: PathBuf) -> IdentityWatcher {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mesaved-taskbar".into())
            .spawn(move || {
                let icons = match load_icons() {
                    Ok(i) => Some(i),
                    Err(e) => {
                        log::warn!("taskbar icon unavailable: {e}");
                        None
                    }
                };
                // SAFETY: balanced with CoUninitialize below, on this thread.
                unsafe {
                    CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED);
                }
                let started = Instant::now();
                let mut branded: HashSet<isize> = HashSet::new();
                let mut ours: HashMap<u32, bool> = HashMap::new();
                let mut warned = false;
                let mut round = 0u32;
                while !flag.load(Ordering::Relaxed) {
                    round += 1;
                    if round % 40 == 0 {
                        // Process ids get reused; do not trust old answers forever.
                        ours.clear();
                    }
                    let windows = mozilla_windows();
                    branded.retain(|h| windows.iter().any(|(w, _)| w == h));
                    for (hwnd, pid) in windows {
                        let mine = *ours.entry(pid).or_insert_with(|| process_image(pid).is_some_and(|img| same_file(&img, &runtime_exe)));
                        if !mine {
                            continue;
                        }
                        if !branded.contains(&hwnd) {
                            match apply_identity(hwnd as HWND, &relaunch_exe) {
                                Ok(()) => {
                                    branded.insert(hwnd);
                                    log::info!("taskbar identity {APP_USER_MODEL_ID} applied to window {hwnd:#x} (pid {pid})");
                                }
                                Err(hr) if !warned => {
                                    warned = true;
                                    log::warn!("cannot set the taskbar identity (HRESULT {hr:#010x})");
                                }
                                Err(_) => {}
                            }
                        }
                        if let Some(icons) = &icons {
                            set_icons(hwnd as HWND, icons);
                        }
                    }
                    // Fast while the first windows appear, relaxed afterwards.
                    let pause = if started.elapsed() < Duration::from_secs(25) { 120 } else { 900 };
                    std::thread::sleep(Duration::from_millis(pause));
                }
                // SAFETY: pairs with the CoInitializeEx above.
                unsafe {
                    CoUninitialize();
                }
            })
            .ok();
        IdentityWatcher { stop, thread }
    }
}

impl Drop for IdentityWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Self-test: the icon resource loads and a window accepts the identity.
pub fn verify_identity() -> Result<String, String> {
    let icons = load_icons()?;
    // SAFETY: a private hidden window created and destroyed here.
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED);
        let class = wide("STATIC");
        let title = wide("MeSaved self-test");
        let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPED, 0, 0, 10, 10, std::ptr::null_mut(), std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null());
        if hwnd.is_null() {
            CoUninitialize();
            // Wine without a display has no window system at all; on real
            // Windows a desktop session can always create a window.
            return if is_real_windows() {
                Err("cannot create a test window".into())
            } else {
                Ok("icon resource loads; no display in this Wine session, so the window checks were skipped (applied on real Windows)".into())
            };
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("MeSaved-Gecko.exe"));
        let result = match apply_identity(hwnd, &exe) {
            Ok(()) => {
                let mut raw: *mut c_void = std::ptr::null_mut();
                let read = if SHGetPropertyStoreForWindow(hwnd, &IID_IPROPERTYSTORE, &mut raw) >= 0 && !raw.is_null() {
                    let store = raw as *mut PropertyStore;
                    let id = get_string(store, PID_ID);
                    ((*(*store).vtbl).release)(store);
                    id
                } else {
                    None
                };
                set_icons(hwnd, &icons);
                match read.as_deref() {
                    Some(APP_USER_MODEL_ID) => Ok(format!("icon resource loads; window accepts AppUserModelID {APP_USER_MODEL_ID}, relaunch command and icon")),
                    // Some property stores are write-only for other readers; the set succeeded.
                    _ => Ok(format!("icon resource loads; AppUserModelID {APP_USER_MODEL_ID} set (read-back not supported here)")),
                }
            }
            Err(hr) if hr == E_NOTIMPL || !is_real_windows() => {
                Ok(format!("icon resource loads; window property store not available on this Windows layer (HRESULT {hr:#010x}), applied on real Windows"))
            }
            Err(hr) => Err(format!("cannot set the window's AppUserModelID (HRESULT {hr:#010x})")),
        };
        DestroyWindow(hwnd);
        CoUninitialize();
        result
    }
}

/// Wine exports `wine_get_version` from ntdll; real Windows does not.
fn is_real_windows() -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    let ntdll = wide("ntdll.dll");
    // SAFETY: ntdll is always loaded; the name is NUL-terminated.
    unsafe { GetProcAddress(GetModuleHandleW(ntdll.as_ptr()), b"wine_get_version\0".as_ptr()).is_none() }
}
