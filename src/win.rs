//! Windows shell integration: drives, Recycle Bin, clipboard file transfer, launching,
//! Open with / Properties dialogs, network shares and dragging files out to other apps.
//!
//! Non-Windows builds get inert fallbacks so the rest of the app still compiles.

use std::path::{Path, PathBuf};

use crate::fs::{DriveInfo, DriveKind};

/// A process that has a file open, as reported by the Restart Manager.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LockHolder {
    pub pid: u32,
    /// Process start time (FILETIME); with `pid` it identifies the process even if the ID is reused.
    pub started: u64,
    /// The app's display name ("Microsoft Word"), or "Folio" for this process.
    pub name: String,
    /// A windowed app Folio may ask to close: not Explorer, a service, a console or Folio itself.
    pub closable: bool,
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Foundation::*;
    use windows::Win32::NetworkManagement::NetManagement::{MAX_PREFERRED_LENGTH, NetApiBufferFree};
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode};
    use windows::Win32::System::Memory::*;
    use windows::Win32::System::Ole::*;
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_CONTROL, VK_LBUTTON, VK_SHIFT};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{BOOL, HRESULT, Interface, PCWSTR, PWSTR, implement, w};

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        std::ffi::OsString::from_wide(&buf[..len]).to_string_lossy().into_owned()
    }

    /// Stops Windows from showing "insert a disk" dialogs when probing empty drives.
    pub fn init_process() {
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
        }
    }

    /// Lowers this thread's disk and CPU priority (indexing shouldn't slow anything down).
    pub fn background_io_priority() {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }

    pub fn com_init_thread() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        }
    }

    // ---- drives ------------------------------------------------------------------

    pub fn logical_drive_mask() -> u32 {
        unsafe { GetLogicalDrives() }
    }

    pub fn drive_kind(root: &Path) -> DriveKind {
        let w = wide(root);
        match unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) } {
            2 => DriveKind::Removable,
            3 => DriveKind::Fixed,
            4 => DriveKind::Network,
            5 => DriveKind::CdRom,
            6 => DriveKind::RamDisk,
            _ => DriveKind::Unknown,
        }
    }

    /// Queries one drive. May block for a while on disconnected network drives, so call it
    /// off the UI thread.
    pub fn drive_info(root: &Path) -> DriveInfo {
        let kind = drive_kind(root);
        let root_w = wide(root);
        let mut remote = None;
        if kind == DriveKind::Network {
            let local = wide(crate::fs::drive_label(root));
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let r = unsafe { WNetGetConnectionW(PCWSTR(local.as_ptr()), Some(PWSTR(buf.as_mut_ptr())), &mut len) };
            if r == NO_ERROR || r == ERROR_CONNECTION_UNAVAIL {
                remote = Some(from_wide(&buf));
            }
            if r == ERROR_CONNECTION_UNAVAIL {
                // A remembered connection that isn't connected: asking it for free space
                // would only wait on the network (or try to reconnect).
                return DriveInfo { root: root.to_path_buf(), label: String::new(), kind, total: None, free: None, remote, connected: false };
            }
        }
        let mut free = 0u64;
        let mut total = 0u64;
        let space_ok =
            unsafe { GetDiskFreeSpaceExW(PCWSTR(root_w.as_ptr()), Some(&mut free), Some(&mut total), None) }.is_ok();
        let mut label = vec![0u16; 261];
        let label = if space_ok
            && unsafe {
                GetVolumeInformationW(PCWSTR(root_w.as_ptr()), Some(&mut label), None, None, None, None)
            }
            .is_ok()
        {
            from_wide(&label)
        } else {
            String::new()
        };
        DriveInfo {
            root: root.to_path_buf(),
            label,
            kind,
            total: space_ok.then_some(total),
            free: space_ok.then_some(free),
            remote,
            connected: space_ok,
        }
    }

    pub fn drive_roots() -> Vec<PathBuf> {
        let mask = logical_drive_mask();
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
            .collect()
    }

    /// How long `drives` waits for all drives together before reporting the slow ones as
    /// disconnected (a dead server can stall `GetDiskFreeSpaceExW` for a long time).
    const DRIVE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);

    /// A probe of one drive, shared by every `drives` call made while it runs.
    struct Probe {
        started: std::time::Instant,
        result: std::sync::Mutex<Option<DriveInfo>>,
        done: std::sync::Condvar,
    }

    /// Probes still running, by drive root (possibly from an earlier call that gave up on them).
    fn probes() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Probe>>> {
        static MAP: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Probe>>>> =
            std::sync::OnceLock::new();
        MAP.get_or_init(Default::default)
    }

    fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What `drives` reports for a drive whose probe didn't answer in time.
    fn unresponsive_drive(root: PathBuf) -> DriveInfo {
        let kind = drive_kind(&root);
        DriveInfo { root, label: String::new(), kind, total: None, free: None, remote: None, connected: false }
    }

    /// The running probe of `root`, or a new one.
    fn probe(root: &Path) -> std::sync::Arc<Probe> {
        let mut map = lock(probes());
        if let Some(running) = map.get(root) {
            return running.clone();
        }
        let probe = std::sync::Arc::new(Probe {
            started: std::time::Instant::now(),
            result: std::sync::Mutex::new(None),
            done: std::sync::Condvar::new(),
        });
        map.insert(root.to_path_buf(), probe.clone());
        drop(map);
        let (job, path) = (probe.clone(), root.to_path_buf());
        let spawned = std::thread::Builder::new().name("folio-drive-probe".into()).spawn(move || {
            let info = drive_info(&path);
            *lock(&job.result) = Some(info);
            job.done.notify_all();
            let mut map = lock(probes());
            if map.get(&path).is_some_and(|p| std::sync::Arc::ptr_eq(p, &job)) {
                map.remove(&path);
            }
        });
        if spawned.is_err() {
            *lock(&probe.result) = Some(unresponsive_drive(root.to_path_buf()));
            lock(probes()).remove(root);
        }
        probe
    }

    pub fn drives() -> Vec<DriveInfo> {
        // Probe in parallel so one slow network drive doesn't hold up the rest, and wait no
        // longer than `DRIVE_PROBE_TIMEOUT` from each probe's start. Calls made while a probe
        // runs share it, so a hung server never piles up blocked threads, and a probe that
        // has already timed out is reported as disconnected without waiting again.
        let deadline = std::time::Instant::now() + DRIVE_PROBE_TIMEOUT;
        let roots = drive_roots();
        let running: Vec<_> = roots.iter().map(|root| probe(root)).collect();
        roots
            .into_iter()
            .zip(running)
            .map(|(root, probe)| {
                let until = deadline.min(probe.started + DRIVE_PROBE_TIMEOUT);
                let left = until.saturating_duration_since(std::time::Instant::now());
                let result = lock(&probe.result);
                let (result, _) = probe.done.wait_timeout_while(result, left, |r| r.is_none()).unwrap_or_else(|e| e.into_inner());
                result.clone().unwrap_or_else(|| unresponsive_drive(root))
            })
            .collect()
    }

    /// Roots of fixed drives (`GetDriveTypeW == DRIVE_FIXED`) without probing free space,
    /// so a spinning HDD at boot is never dropped by the 2.5 s drive-probe timeout.
    pub fn fixed_drive_roots() -> Vec<PathBuf> {
        drive_roots().into_iter().filter(|r| drive_kind(r) == DriveKind::Fixed).collect()
    }

    // ---- type names -------------------------------------------------------------------

    /// Windows' description of a file type ("Text Document"), cached per extension. Reads
    /// the registry only (no file access).
    pub fn type_name(ext: &str) -> Option<String> {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
        let key = ext.to_lowercase();
        let cache = CACHE.get_or_init(Default::default);
        if let Some(v) = cache.lock().unwrap().get(&key) {
            return v.clone();
        }
        let name = wide(if key.is_empty() { "file".to_string() } else { format!("file.{key}") });
        let mut info = SHFILEINFOW::default();
        let r = unsafe {
            SHGetFileInfoW(
                PCWSTR(name.as_ptr()),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
            )
        };
        let desc = (r != 0).then(|| from_wide(&info.szTypeName)).filter(|s| !s.is_empty());
        let mut c = cache.lock().unwrap();
        if c.len() > 4000 {
            c.clear();
        }
        c.insert(key, desc.clone());
        desc
    }

    // ---- Recycle Bin & deletion ---------------------------------------------------

    /// Whether Windows keeps a Recycle Bin for this location. Network shares and
    /// removable drives don't, and deleting there would be permanent.
    pub fn recycle_supported(path: &Path) -> bool {
        if crate::fs::unc_server(path).is_some() {
            return false;
        }
        let root: PathBuf = path.components().take(2).collect();
        matches!(drive_kind(&root), DriveKind::Fixed)
    }

    /// Sends one item to the Recycle Bin. Never deletes permanently without asking: if the
    /// shell can't recycle (e.g. item too big), Windows shows its own confirmation.
    pub fn recycle(path: &Path) -> Result<(), String> {
        let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
        from.extend([0, 0]);
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        let r = unsafe { SHFileOperationW(&mut op) };
        if op.fAnyOperationsAborted.as_bool() {
            return Err("Cancelled.".into());
        }
        if r != 0 {
            return Err(shell_op_error(r));
        }
        if path.symlink_metadata().is_ok() {
            return Err("The item is still there; Windows didn't recycle it.".into());
        }
        Ok(())
    }

    fn shell_op_error(code: i32) -> String {
        match code {
            0x02 | 0x7C => "The item no longer exists.".into(),
            0x05 | 0x78 => "Access denied.".into(),
            0x20 => crate::ops::IN_USE.into(),
            0x4C7 | 0x75 => "Cancelled.".into(),
            c => format!("{} (code {c:#x})", std::io::Error::from_raw_os_error(c)),
        }
    }

    // ---- files in use (Restart Manager) ---------------------------------------------

    struct RmSession(u32);

    impl Drop for RmSession {
        fn drop(&mut self) {
            unsafe {
                let _ = windows::Win32::System::RestartManager::RmEndSession(self.0);
            }
        }
    }

    fn rm_session() -> Option<RmSession> {
        use windows::Win32::System::RestartManager::{CCH_RM_SESSION_KEY, RmStartSession};
        let mut handle = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        let r = unsafe { RmStartSession(&mut handle, None, PWSTR(key.as_mut_ptr())) };
        (r == ERROR_SUCCESS).then_some(RmSession(handle))
    }

    fn filetime_u64(f: FILETIME) -> u64 {
        (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
    }

    /// Processes that have any of `files` open, one entry per process. Empty when none do
    /// or Windows can't tell. The Restart Manager takes files, not folders.
    pub fn lock_holders(files: &[PathBuf]) -> Vec<LockHolder> {
        use windows::Win32::System::RestartManager::*;
        if files.is_empty() {
            return Vec::new();
        }
        let Some(s) = rm_session() else { return Vec::new() };
        let wides: Vec<Vec<u16>> = files.iter().map(wide).collect();
        let ptrs: Vec<PCWSTR> = wides.iter().map(|w| PCWSTR(w.as_ptr())).collect();
        for chunk in ptrs.chunks(256) {
            if unsafe { RmRegisterResources(s.0, Some(chunk), None, None) } != ERROR_SUCCESS {
                return Vec::new();
            }
        }
        let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();
        let mut ok = false;
        // The list can grow between the size query and the read; try a few times.
        for _ in 0..4 {
            let (mut needed, mut count, mut reasons) = (0u32, infos.len() as u32, 0u32);
            let buf = if infos.is_empty() { None } else { Some(infos.as_mut_ptr()) };
            let r = unsafe { RmGetList(s.0, &mut needed, &mut count, buf, &mut reasons) };
            if r == ERROR_SUCCESS {
                infos.truncate(count as usize);
                ok = true;
                break;
            }
            if r != ERROR_MORE_DATA {
                break;
            }
            infos = vec![RM_PROCESS_INFO::default(); needed as usize + 2];
        }
        if !ok {
            return Vec::new();
        }
        let me = std::process::id();
        let mut out: Vec<LockHolder> = Vec::new();
        for i in &infos {
            let pid = i.Process.dwProcessId;
            if out.iter().any(|h| h.pid == pid) {
                continue;
            }
            let mut name = from_wide(&i.strAppName);
            if pid == me {
                name = "Folio".into();
            } else if name.is_empty() {
                name = format!("process {pid}");
            }
            let windowed = i.ApplicationType == RmMainWindow || i.ApplicationType == RmOtherWindow;
            out.push(LockHolder { pid, started: filetime_u64(i.Process.ProcessStartTime), name, closable: windowed && pid != me });
        }
        out
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Asks an app to close exactly as clicking its windows' close buttons would (it may ask
    /// to save, or refuse); never forces it. Only the process found earlier is affected (a
    /// reused process ID is recognised by its start time). `Ok(true)`: it exited within a
    /// few seconds; `Ok(false)`: it's still running (probably asking about unsaved work).
    pub fn close_app(h: &LockHolder) -> Result<bool, String> {
        use windows::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE};
        if !h.closable {
            return Err(format!("Folio doesn't close {}.", h.name));
        }
        let proc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, h.pid) } {
            Ok(p) => OwnedHandle(p),
            Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(true), // already gone
            Err(_) => return Err(format!("{} can't be closed from Folio (it may be running as administrator).", h.name)),
        };
        let (mut created, mut exited, mut kernel, mut user) = Default::default();
        if unsafe { GetProcessTimes(proc.0, &mut created, &mut exited, &mut kernel, &mut user) }.is_err() || filetime_u64(created) != h.started {
            return Ok(true); // the process we found has exited; this ID now belongs to another
        }
        struct Find {
            pid: u32,
            windows: Vec<HWND>,
        }
        unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let find = unsafe { &mut *(lparam.0 as *mut Find) };
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|o| !o.is_invalid());
            if pid == find.pid && !owned && unsafe { IsWindowVisible(hwnd) }.as_bool() {
                find.windows.push(hwnd);
            }
            true.into()
        }
        let mut find = Find { pid: h.pid, windows: Vec::new() };
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut find as *mut Find as isize));
        }
        if find.windows.is_empty() {
            return Err(format!("{} has no open window to close. Close it yourself, then try again.", h.name));
        }
        for hwnd in find.windows {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        Ok(unsafe { WaitForSingleObject(proc.0, 5000) } == WAIT_OBJECT_0)
    }

    /// The program a `shell:AppsFolder` entry runs and whether it passes arguments: the
    /// shortcut's target, or the entry's own path (`{known folder}\rest`) for unlinked programs.
    fn app_program(id: &str, target: Option<&Path>) -> (Option<PathBuf>, bool) {
        /// `System.Link.Arguments`.
        const PKEY_LINK_ARGUMENTS: windows::Win32::Foundation::PROPERTYKEY = windows::Win32::Foundation::PROPERTYKEY {
            fmtid: windows::core::GUID::from_u128(0x436f2667_14e2_4feb_b30a_146c53b5b674),
            pid: 100,
        };
        let w = wide(format!(r"shell:AppsFolder\{id}"));
        let args = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem2>(PCWSTR(w.as_ptr()), None) }
            .ok()
            .and_then(|item| unsafe { item.GetString(&PKEY_LINK_ARGUMENTS) }.ok())
            .is_some_and(|p| {
                let s = unsafe { p.to_string() }.unwrap_or_default();
                unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _)) };
                !s.trim().is_empty()
            });
        let exe = target.map(Path::to_path_buf).or_else(|| {
            let rest = id.strip_prefix('{')?;
            let (guid, tail) = rest.split_once("}\\")?;
            let guid = windows::core::GUID::try_from(guid).ok()?;
            let base = unsafe { SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None) }.ok()?;
            let dir = unsafe { base.to_string() }.ok();
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(base.0 as *const _)) };
            Some(PathBuf::from(dir?).join(tail))
        });
        (exe, args)
    }

    /// The AppUserModelID set on a window (Store app frames, browsers and other apps that
    /// group their own taskbar buttons).
    fn window_app_id(hwnd: HWND) -> Option<String> {
        use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
        use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
        /// `System.AppUserModel.ID`.
        const PKEY_APP_ID: windows::Win32::Foundation::PROPERTYKEY = windows::Win32::Foundation::PROPERTYKEY {
            fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
            pid: 5,
        };
        unsafe {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
            let value = store.GetValue(&PKEY_APP_ID).ok()?;
            let p = PropVariantToStringAlloc(&value).ok()?;
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            s.filter(|s| !s.is_empty())
        }
    }

    /// A process's AppUserModelID (packaged apps only) and program.
    fn process_identity(pid: u32) -> (Option<String>, Option<PathBuf>) {
        use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else { return (None, None) };
        let h = OwnedHandle(h);
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let aumid = (unsafe { GetApplicationUserModelId(h.0, &mut len, Some(PWSTR(buf.as_mut_ptr()))) } == ERROR_SUCCESS)
            .then(|| from_wide(&buf))
            .filter(|s| !s.is_empty());
        let mut len = buf.len() as u32;
        let image = unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }
            .ok()
            .map(|()| PathBuf::from(from_wide(&buf[..len as usize])));
        (aumid, image)
    }

    /// Brings forward the most recently used open window of a Start menu app (`id` in
    /// `shell:AppsFolder`, `target` its shortcut's program), restoring it if minimized.
    /// `false`: no window was recognised as the app's (launch it instead). Needs COM.
    pub fn activate_app_window(id: &str, target: Option<&Path>) -> bool {
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::*;
        com_init_thread();
        let (exe, args) = app_program(id, target);
        let m = crate::apps::WindowMatch::new(id, exe, args);
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe { &mut *(lparam.0 as *mut Vec<HWND>) }.push(hwnd);
            true.into()
        }
        // Top-level windows, most recently used first.
        let mut tops: Vec<HWND> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&mut tops as *mut _ as isize));
        }
        let me = unsafe { GetCurrentProcessId() };
        let mut processes: std::collections::HashMap<u32, (Option<String>, Option<PathBuf>)> = Default::default();
        for hwnd in tops {
            // Windows with a taskbar button: shown, unowned, not tool windows, and not cloaked
            // (suspended Store apps, other virtual desktops).
            let shown = unsafe {
                IsWindowVisible(hwnd).as_bool()
                    && !GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid())
                    && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
                    && GetWindowTextLengthW(hwnd) > 0
            };
            if !shown {
                continue;
            }
            let mut cloaked = 0u32;
            let _ = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4) };
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if cloaked != 0 || pid == 0 || pid == me {
                continue;
            }
            let (process_id, image) = processes.entry(pid).or_insert_with(|| process_identity(pid));
            let aumid = window_app_id(hwnd).or_else(|| process_id.clone());
            if !m.matches(aumid.as_deref(), image.as_deref()) {
                continue;
            }
            if std::env::var_os("FOLIO_DEBUG").is_some() {
                eprintln!("quickdraw: {id} has window {hwnd:?} ({aumid:?}, {image:?}); activating");
            }
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            return true;
        }
        false
    }

    /// Gives memory the process isn't using back to Windows: compacts the heap (returning
    /// whole free blocks) and trims the working set. Pages still in use come back on demand,
    /// so this only costs a few soft page faults later. For idle, window-less moments.
    pub fn trim_memory() {
        use windows::Win32::System::Memory::{GetProcessHeap, HEAP_NONE, HeapCompact};
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        unsafe {
            if let Ok(heap) = GetProcessHeap() {
                HeapCompact(heap, HEAP_NONE);
            }
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }

    // ---- launching -----------------------------------------------------------------

    fn shell_execute(verb: Option<&str>, file: &Path, params: Option<&str>) -> Result<(), String> {
        com_init_thread();
        let file_w = wide(file);
        let verb_w = verb.map(wide);
        let params_w = params.map(wide);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_INVOKEIDLIST,
            lpVerb: verb_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: params_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.map_err(|e| {
            let code = e.code().0 as u32 & 0xFFFF;
            match code {
                1223 => "Cancelled.".to_string(),
                1155 => "No app is associated with this file type. Use Open with to pick one.".to_string(),
                2 | 3 => "The file no longer exists.".to_string(),
                _ => e.message().to_string(),
            }
        })
    }

    /// Opens a file with its default app. Blocks briefly; call from a background thread.
    pub fn open_default(path: &Path) -> Result<(), String> {
        if path.symlink_metadata().is_err() {
            return Err("The item no longer exists.".into());
        }
        shell_execute(None, path, None)?;
        add_to_recent(path);
        Ok(())
    }

    /// Adds a file or folder to Windows' Recent items (as File Explorer does when opening
    /// one; also what Quickdraw ranks by). Does nothing when the user turned recent items off.
    pub fn add_to_recent(path: &Path) {
        com_init_thread();
        let p = wide(path);
        unsafe { SHAddToRecentDocs(SHARD_PATHW.0 as u32, Some(p.as_ptr() as *const c_void)) };
    }

    /// Opens anything the shell can parse (`shell:AppsFolder\…`, paths). Blocks briefly.
    pub fn shell_open(target: &str) -> Result<(), String> {
        shell_execute(None, Path::new(target), None)
    }

    /// Starts a program or app as administrator (Windows asks for consent).
    pub fn run_as_admin(target: &str) -> Result<(), String> {
        shell_execute(Some("runas"), Path::new(target), None)
    }

    /// Shows the Windows "Open with" picker.
    pub fn open_with(path: &Path) -> Result<(), String> {
        com_init_thread();
        let file = wide(path);
        let info = OPENASINFO {
            pcszFile: PCWSTR(file.as_ptr()),
            pcszClass: PCWSTR::null(),
            oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_EXEC,
        };
        unsafe { SHOpenWithDialog(None, &info) }.map_err(|e| {
            if e.code().0 as u32 & 0xFFFF == 1223 { "Cancelled.".to_string() } else { e.message().to_string() }
        })
    }

    /// Opens the Windows Properties sheet for a path (non-blocking).
    pub fn show_properties(path: &Path) -> Result<(), String> {
        let file = wide(path);
        let ok = unsafe { SHObjectProperties(None, SHOP_FILEPATH, PCWSTR(file.as_ptr()), PCWSTR::null()) };
        if ok.as_bool() { Ok(()) } else { Err("Windows couldn't show properties for this item.".into()) }
    }

    pub fn open_recycle_bin() {
        let _ = std::process::Command::new("explorer.exe").arg("shell:RecycleBinFolder").spawn();
    }

    pub fn open_in_explorer(path: &Path) {
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
    }

    /// Opens Explorer with the item selected.
    pub fn reveal_in_explorer(path: &Path) {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }

    // ---- clipboard (CF_HDROP + Preferred DropEffect, interoperable with Explorer) ----

    const DROPEFFECT_COPY_V: u32 = 1;
    const DROPEFFECT_MOVE_V: u32 = 2;
    const DROPEFFECT_LINK_V: u32 = 4;

    struct ClipboardGuard;
    impl ClipboardGuard {
        fn open() -> Result<Self, String> {
            for _ in 0..10 {
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Ok(ClipboardGuard);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err("The clipboard is in use by another app.".into())
        }
    }
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn preferred_drop_effect_format() -> u32 {
        unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
    }

    unsafe fn global_from_bytes(bytes: &[u8]) -> Result<HGLOBAL, String> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()).map_err(|e| e.message().to_string())?;
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                let _ = GlobalFree(Some(h));
                return Err("Out of memory.".into());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            let _ = GlobalUnlock(h);
            Ok(h)
        }
    }

    /// Puts files on the clipboard the same way Explorer does, so Explorer can paste them.
    pub fn set_clipboard_files(paths: &[PathBuf], cut: bool) -> Result<(), String> {
        let header = std::mem::size_of::<DROPFILES>();
        let mut list: Vec<u16> = Vec::new();
        for p in paths {
            list.extend(p.as_os_str().encode_wide());
            list.push(0);
        }
        list.push(0);
        let mut bytes = vec![0u8; header + list.len() * 2];
        let df = DROPFILES { pFiles: header as u32, pt: POINT::default(), fNC: false.into(), fWide: true.into() };
        unsafe {
            std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, bytes.as_mut_ptr(), header);
            std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, bytes.as_mut_ptr().add(header), list.len() * 2);
        }
        let effect = if cut { DROPEFFECT_MOVE_V } else { DROPEFFECT_COPY_V | DROPEFFECT_LINK_V };
        let _guard = ClipboardGuard::open()?;
        unsafe {
            EmptyClipboard().map_err(|e| e.message().to_string())?;
            let h = global_from_bytes(&bytes)?;
            SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0))).map_err(|e| e.message().to_string())?;
            let h = global_from_bytes(&effect.to_le_bytes())?;
            SetClipboardData(preferred_drop_effect_format(), Some(HANDLE(h.0))).map_err(|e| e.message().to_string())?;
        }
        Ok(())
    }

    /// Files on the clipboard (from Folio or Explorer) and whether they were cut.
    pub fn clipboard_files() -> Option<(Vec<PathBuf>, bool)> {
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() {
                return None;
            }
            let _guard = ClipboardGuard::open().ok()?;
            let h = GetClipboardData(CF_HDROP.0 as u32).ok()?;
            let hdrop = HDROP(h.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            let mut paths = Vec::new();
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                DragQueryFileW(hdrop, i, Some(&mut buf));
                paths.push(PathBuf::from(from_wide(&buf)));
            }
            let mut cut = false;
            if let Ok(h) = GetClipboardData(preferred_drop_effect_format()) {
                let hg = HGLOBAL(h.0);
                let p = GlobalLock(hg) as *const u32;
                if !p.is_null() {
                    let effect = p.read_unaligned();
                    cut = effect & DROPEFFECT_MOVE_V != 0 && effect & DROPEFFECT_COPY_V == 0;
                    let _ = GlobalUnlock(hg);
                }
            }
            (!paths.is_empty()).then_some((paths, cut))
        }
    }

    pub fn clipboard_has_files() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() }
    }

    pub fn clear_clipboard() {
        if let Ok(_guard) = ClipboardGuard::open() {
            unsafe {
                let _ = EmptyClipboard();
            }
        }
    }

    // ---- network ---------------------------------------------------------------------

    /// Disk shares of `\\server` (hidden `$` shares excluded).
    pub fn net_shares(server: &str) -> Result<Vec<String>, String> {
        let server_w = wide(server);
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut read = 0u32;
        let mut total = 0u32;
        let r = unsafe {
            NetShareEnum(
                PCWSTR(server_w.as_ptr()),
                1,
                &mut buf,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
                None,
            )
        };
        if r != 0 && r != 234 {
            return Err(match r {
                53 => format!("Can't reach {server}. Check the name and your network connection."),
                5 => format!("Access to {server} was denied."),
                c => format!("Couldn't list shares on {server}: {}", std::io::Error::from_raw_os_error(c as i32)),
            });
        }
        let mut shares = Vec::new();
        if !buf.is_null() {
            let items = unsafe { std::slice::from_raw_parts(buf as *const SHARE_INFO_1, read as usize) };
            for item in items {
                let kind = item.shi1_type.0;
                // STYPE_DISKTREE = 0; skip IPC/printers and special (admin) shares.
                if kind & 0xFF == 0 && kind & 0x8000_0000 == 0 {
                    shares.push(unsafe { item.shi1_netname.to_string() }.unwrap_or_default());
                }
            }
            unsafe {
                NetApiBufferFree(Some(buf as *const c_void));
            }
        }
        shares.sort_by(|a, b| crate::fs::natural_cmp(a, b));
        Ok(shares)
    }

    // ---- input state ---------------------------------------------------------------------

    fn key_down(vk: u16) -> bool {
        unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
    }

    /// Whether the left mouse button is physically down right now.
    pub fn left_button_down() -> bool {
        key_down(VK_LBUTTON.0)
    }

    /// (Ctrl, Shift) as physically held right now; works during OLE drags too.
    pub fn modifier_keys() -> (bool, bool) {
        (key_down(VK_CONTROL.0), key_down(VK_SHIFT.0))
    }

    // ---- drag out ------------------------------------------------------------------------

    #[implement(IDropSource)]
    struct DropSource;

    impl IDropSource_Impl for DropSource_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, _keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            if escape.as_bool() {
                DRAGDROP_S_CANCEL
            } else if !key_down(VK_LBUTTON.0) {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }

        fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// Builds the shell's own data object for `paths` (what Explorer uses for drags), which
    /// offers CF_HDROP, shell ID lists and drag-image support.
    unsafe fn shell_data_object(paths: &[PathBuf]) -> Option<IDataObject> {
        unsafe {
            let pidls: Vec<*mut ITEMIDLIST> = paths
                .iter()
                .map(|p| {
                    let w = wide(p);
                    ILCreateFromPathW(PCWSTR(w.as_ptr()))
                })
                .filter(|p| !p.is_null())
                .collect();
            if pidls.is_empty() {
                return None;
            }
            let absolute: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const _).collect();
            let data = SHCreateShellItemArrayFromIDLists(&absolute)
                .and_then(|items| items.BindToHandler::<_, IDataObject>(None, &BHID_DataObject))
                .ok();
            for p in pidls {
                ILFree(Some(p));
            }
            data
        }
    }

    /// Starts a native shell drag of `paths` so they can be dropped on Explorer, the desktop
    /// or other apps (which show their own "Copy to"/"Move to" hint). Runs on its own thread
    /// because the OLE drag loop is modal. `on_ended` runs as soon as the drag loop returns
    /// (the drop has happened); `on_done` runs after the data object is no longer served.
    pub fn start_drag_out(paths: Vec<PathBuf>, on_ended: impl FnOnce() + Send + 'static, on_done: impl FnOnce() + Send + 'static) {
        let ui_thread = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        unsafe {
            let _ = ReleaseCapture();
        }
        std::thread::spawn(move || unsafe {
            use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
            // Share the UI thread's input state so the OLE drag loop on this thread can
            // capture the mouse that is already pressed over our window.
            let me = GetCurrentThreadId();
            let attached = AttachThreadInput(me, ui_thread, true).as_bool();
            let _ = OleInitialize(None);
            let debug = std::env::var_os("FOLIO_DEBUG").is_some();
            let mut on_ended = Some(on_ended);
            if let Some(data) = shell_data_object(&paths) {
                // Ask targets to complete the drop synchronously; otherwise Explorer reads the
                // data object asynchronously after this thread has gone away.
                if let Ok(async_cap) = data.cast::<IDataObjectAsyncCapability>() {
                    let _ = async_cap.SetAsyncMode(false);
                }
                let source: IDropSource = DropSource.into();
                let r = SHDoDragDrop(None, &data, &source, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
                if let Some(f) = on_ended.take() {
                    f();
                }
                // Keep serving the data object briefly in case a target still reads it.
                let until = std::time::Instant::now() + std::time::Duration::from_millis(1500);
                let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
                while std::time::Instant::now() < until {
                    while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE).as_bool() {
                        let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                        windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                if debug {
                    eprintln!("SHDoDragDrop -> {r:?}");
                }
            } else if debug {
                eprintln!("no data object for {paths:?}");
            }
            if let Some(f) = on_ended.take() {
                f();
            }
            OleUninitialize();
            if attached {
                let _ = AttachThreadInput(me, ui_thread, false);
            }
            on_done();
        });
    }

    /// Whether the drag-out data object offers CF_HDROP (so other apps receive file paths).
    #[allow(dead_code)]
    pub fn data_object_has_hdrop(paths: &[PathBuf]) -> bool {
        unsafe {
            let _ = OleInitialize(None);
            let Some(data) = shell_data_object(paths) else { return false };
            let fmt = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            data.QueryGetData(&fmt) == S_OK
        }
    }

    /// Renames `src` to `dst` on the same volume in one step. With `replace`, an existing
    /// file is replaced atomically; without it the call fails if `dst` exists, so a file
    /// that appears concurrently is never overwritten. A failure leaves both files intact.
    pub fn move_file(src: &Path, dst: &Path, replace: bool) -> std::io::Result<()> {
        let (s, d) = (wide(src), wide(dst));
        let flags = if replace { MOVEFILE_REPLACE_EXISTING } else { MOVE_FILE_FLAGS(0) };
        unsafe { MoveFileExW(PCWSTR(s.as_ptr()), PCWSTR(d.as_ptr()), flags) }
            .map_err(|e| std::io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32))
    }

    /// (volume serial, file index) of an item without following links; `None` when the
    /// file system doesn't provide stable IDs.
    pub fn file_id(path: &Path) -> Option<(u32, u64)> {
        let w = wide(path);
        unsafe {
            let h = CreateFileW(
                PCWSTR(w.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .ok()?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let ok = GetFileInformationByHandle(h, &mut info).is_ok();
            let _ = CloseHandle(h);
            let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
            (ok && index != 0).then_some((info.dwVolumeSerialNumber, index))
        }
    }

    /// Window-relative logical position -> screen pixels (for native popup menus).
    pub fn client_to_screen(window: &gpui_kit::Window, p: gpui_kit::Point<gpui_kit::Pixels>) -> (i32, i32) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let scale = window.scale_factor();
        let mut pt = POINT { x: (f32::from(p.x) * scale) as i32, y: (f32::from(p.y) * scale) as i32 };
        if let Ok(h) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ClientToScreen(HWND(w.hwnd.get() as *mut c_void), &mut pt);
                }
            }
        }
        (pt.x, pt.y)
    }

    /// Includes native video children when determining whether the pointer is over Peek.
    pub fn pointer_over_client(window: &gpui_kit::Window, bounds: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, GetCursorPos, IsChild, WindowFromPoint};

        let Ok(handle) = HasWindowHandle::window_handle(window) else { return false };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else { return false };
        let hwnd = HWND(handle.hwnd.get() as *mut c_void);
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return false;
        }
        let (left, top) = client_to_screen(window, bounds.origin);
        let (right, bottom) = client_to_screen(window, gpui_kit::point(bounds.right(), bounds.bottom()));
        if cursor.x < left || cursor.x >= right || cursor.y < top || cursor.y >= bottom {
            return false;
        }
        let hit = unsafe { WindowFromPoint(cursor) };
        hit == hwnd || unsafe { IsChild(hwnd, hit).as_bool()
            || (!hit.is_invalid() && GetAncestor(hit, GA_ROOTOWNER) == GetAncestor(hwnd, GA_ROOTOWNER)) }
    }

    pub fn native_window_id(window: &gpui_kit::Window) -> isize {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match HasWindowHandle::window_handle(window).ok().map(|handle| handle.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        }
    }

    /// Windows' folder picker, owned by `owner` (an HWND, 0 for none). Blocks until it closes,
    /// so call it on a worker thread: running its modal loop inside a GPUI handler would
    /// re-enter the app. `None` when cancelled.
    pub fn pick_folder(owner: isize, title: &str, initial: Option<&Path>) -> Option<PathBuf> {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let options = dialog.GetOptions().ok()?;
            dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST).ok()?;
            let title = wide(title);
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
            if let Some(dir) = initial.filter(|d| d.is_dir()) {
                let w = wide(dir);
                if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None) {
                    let _ = dialog.SetFolder(&item);
                }
            }
            let owner = (owner != 0).then(|| HWND(owner as *mut c_void));
            dialog.Show(owner).ok()?;
            let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = name.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(name.0 as *const c_void));
            path
        }
    }

    /// Windows' file picker (one file), owned by `owner`. Blocks like [`pick_folder`], so call
    /// it on a worker thread. `None` when cancelled.
    pub fn pick_file(owner: isize, title: &str) -> Option<PathBuf> {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let options = dialog.GetOptions().ok()?;
            dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NODEREFERENCELINKS).ok()?;
            let title = wide(title);
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
            let owner = (owner != 0).then(|| HWND(owner as *mut c_void));
            dialog.Show(owner).ok()?;
            let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = name.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(name.0 as *const c_void));
            path
        }
    }

    pub fn own_peek_window(window: &gpui_kit::Window, owner: isize) {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::s;
        #[repr(C)]
        struct AccentPolicy {
            state: u32,
            flags: u32,
            color: u32,
            animation_id: u32,
        }
        #[repr(C)]
        struct WindowCompositionAttribData {
            attrib: u32,
            data: *mut c_void,
            size: usize,
        }
        let hwnd = HWND(native_window_id(window) as *mut c_void);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner);
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let style = (style & !(WS_CAPTION.0 | WS_THICKFRAME.0 | WS_BORDER.0 | WS_DLGFRAME.0 | WS_SYSMENU.0)) | WS_POPUP.0;
            SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let ex = (ex & !(WS_EX_TOPMOST.0 | WS_EX_WINDOWEDGE.0 | WS_EX_DLGMODALFRAME.0 | WS_EX_CLIENTEDGE.0)) | WS_EX_TOOLWINDOW.0;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
            // Clear GPUI's ACCENT_ENABLE_TRANSPARENTGRADIENT so DirectComposition composites pure per-pixel alpha.
            if let Ok(user32) = GetModuleHandleW(w!("user32.dll")) {
                if let Some(proc) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) {
                    let set_attr: unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL =
                        std::mem::transmute(proc);
                    let mut accent = AccentPolicy { state: 0, flags: 0, color: 0, animation_id: 0 };
                    let mut data = WindowCompositionAttribData {
                        attrib: 0x13,
                        data: &mut accent as *mut _ as *mut c_void,
                        size: std::mem::size_of::<AccentPolicy>(),
                    };
                    let _ = set_attr(hwnd, &mut data);
                }
            }
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
    }

    /// Shows the reused Peek window; showing activates it because Folio owns the foreground.
    pub fn show_peek_hwnd(hwnd: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOW, ShowWindow};
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_SHOW);
        }
    }

    /// Hides Peek instead of destroying it, so the next open skips window and GPU setup.
    pub fn hide_peek_hwnd(hwnd: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_HIDE);
        }
    }

    /// Makes a borderless, always-on-top tool window (no taskbar button) with per-pixel alpha.
    pub fn style_palette_window(window: &gpui_kit::Window) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        own_peek_window(window, 0);
        let hwnd = HWND(native_window_id(window) as *mut c_void);
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    /// Work area and DPI scale of the monitor under the mouse pointer.
    pub fn pointer_monitor() -> Option<(RECT, f32)> {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut cursor = POINT::default();
        unsafe {
            GetCursorPos(&mut cursor).ok()?;
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return None;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            Some((info.rcWork, dx.max(96) as f32 / 96.))
        }
    }

    /// Places the palette (logical size) horizontally centered, a fifth of the way down the
    /// monitor under the pointer, shows it on top and gives it the keyboard.
    pub fn show_palette_hwnd(hwnd: isize, width: f32, height: f32) {
        place_palette(hwnd, width, height, true);
    }

    /// Puts a visible palette back where [`show_palette_hwnd`] placed it. GPUI's first
    /// `activate_window` applies the bounds the window was created with, a moment later.
    pub fn replace_palette_hwnd(hwnd: isize, width: f32, height: f32) {
        place_palette(hwnd, width, height, false);
    }

    fn place_palette(hwnd: isize, width: f32, height: f32, show: bool) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let hwnd = HWND(hwnd as *mut c_void);
        unsafe {
            if !show && !IsWindowVisible(hwnd).as_bool() {
                return;
            }
            if let Some((work, scale)) = pointer_monitor() {
                let w = ((width * scale) as i32).min(work.right - work.left);
                let h = ((height * scale) as i32).min(work.bottom - work.top);
                let x = work.left + (work.right - work.left - w) / 2;
                let y = work.top + (work.bottom - work.top) / 5;
                let flags = if show { SWP_SHOWWINDOW } else { SWP_NOACTIVATE };
                let r = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, flags);
                if !show {
                    return;
                }
                if std::env::var_os("FOLIO_DEBUG").is_some() {
                    eprintln!("palette: placed at {x},{y} {w}x{h} scale {scale}: {r:?}");
                }
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }

    /// Changes the palette's height (logical pixels), keeping its top edge.
    pub fn resize_palette_hwnd(hwnd: isize, width: f32, height: f32, scale: f32) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            let _ = SetWindowPos(
                HWND(hwnd as *mut c_void),
                None,
                0,
                0,
                (width * scale).round() as i32,
                (height * scale).round() as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn is_foreground(hwnd: isize) -> bool {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize == hwnd }
    }

    fn peek_work_area(owner: isize) -> Option<RECT> {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe {
            let monitor = MonitorFromWindow(HWND(owner as *mut c_void), MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &mut info).as_bool().then_some(info.rcWork)
        }
    }

    pub fn peek_display_geometry(owner: isize) -> Option<(gpui_kit::Size<gpui_kit::Pixels>, f32)> {
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        let rect = peek_work_area(owner)?;
        let dpi = unsafe { GetDpiForWindow(HWND(owner as *mut c_void)) };
        if dpi == 0 { return None; }
        let scale = dpi as f32 / 96.;
        let width = gpui_kit::px((rect.right - rect.left) as f32 / scale);
        let height = gpui_kit::px((rect.bottom - rect.top) as f32 / scale);
        Some((gpui_kit::size(width, height), scale))
    }

    pub fn preview_image_pixel_bounds() -> Option<(u32, u32)> {
        use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

        unsafe extern "system" fn collect(_: HMONITOR, _: HDC, rect: *mut RECT, data: LPARAM) -> BOOL {
            let rect = unsafe { &*rect };
            let bounds = unsafe { &mut *(data.0 as *mut (u32, u32)) };
            bounds.0 = bounds.0.max((rect.right - rect.left).max(0) as u32);
            bounds.1 = bounds.1.max((rect.bottom - rect.top).max(0) as u32);
            true.into()
        }

        let mut bounds = (0, 0);
        let ok = unsafe {
            EnumDisplayMonitors(None, None, Some(collect), LPARAM(std::ptr::from_mut(&mut bounds) as isize))
        };
        (ok.as_bool() && bounds.0 > 0 && bounds.1 > 0).then_some(bounds)
    }

    pub fn center_peek_hwnd(hwnd: isize, owner: isize, width: i32, height: i32) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let Some(rect) = peek_work_area(owner) else { return };
        let width = width.clamp(1, (rect.right - rect.left).max(1));
        let height = height.clamp(1, (rect.bottom - rect.top).max(1));
        let x = rect.left + (rect.right - rect.left - width) / 2;
        let y = rect.top + (rect.bottom - rect.top - height) / 2;
        unsafe {
            let _ = SetWindowPos(HWND(hwnd as *mut c_void), None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
        repaint_peek_now(hwnd);
    }

    /// Resizing drops the swap chain's contents; until the next WM_PAINT a shown (transparent)
    /// Peek would vanish for a frame. Paint the new size right away instead. No-op while hidden.
    fn repaint_peek_now(hwnd: isize) {
        use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
        unsafe {
            let _ = RedrawWindow(Some(HWND(hwnd as *mut c_void)), None, None, RDW_INVALIDATE | RDW_UPDATENOW);
        }
    }

    /// Puts a decoded image (first frame, BGRA) on the clipboard as a 32-bit DIB with alpha
    /// and as PNG, which apps that keep transparency prefer.
    pub fn set_clipboard_image(image: &gpui_kit::RenderImage) -> Result<(), String> {
        use image::ImageEncoder;
        use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BITMAPV5HEADER};
        let size = image.size(0);
        let (width, height) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
        let bgra = image.as_bytes(0).ok_or("no pixels")?;
        let stride = width as usize * 4;
        if width == 0 || height == 0 || bgra.len() < stride * height as usize {
            return Err("no pixels".into());
        }
        let mut rgba = bgra[..stride * height as usize].to_vec();
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)
            .map_err(|e| e.to_string())?;
        let header = BITMAPV5HEADER {
            bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: width as i32,
            bV5Height: height as i32,
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5SizeImage: (stride * height as usize) as u32,
            bV5RedMask: 0x00ff_0000,
            bV5GreenMask: 0x0000_ff00,
            bV5BlueMask: 0x0000_00ff,
            bV5AlphaMask: 0xff00_0000,
            bV5CSType: 0x7352_4742, // LCS_sRGB
            bV5Intent: 4,           // LCS_GM_IMAGES
            ..Default::default()
        };
        let header_len = std::mem::size_of::<BITMAPV5HEADER>();
        let mut dib = Vec::with_capacity(header_len + stride * height as usize);
        dib.extend_from_slice(unsafe { std::slice::from_raw_parts(&header as *const BITMAPV5HEADER as *const u8, header_len) });
        // Bottom-up rows: some apps mishandle top-down (negative height) DIBs.
        for row in (0..height as usize).rev() {
            dib.extend_from_slice(&bgra[row * stride..(row + 1) * stride]);
        }
        let _guard = ClipboardGuard::open()?;
        unsafe {
            EmptyClipboard().map_err(|e| e.message().to_string())?;
            let h = global_from_bytes(&dib)?;
            SetClipboardData(CF_DIBV5.0 as u32, Some(HANDLE(h.0))).map_err(|e| e.message().to_string())?;
            let format = RegisterClipboardFormatW(w!("PNG"));
            if format != 0 {
                let h = global_from_bytes(&png)?;
                let _ = SetClipboardData(format, Some(HANDLE(h.0)));
            }
        }
        Ok(())
    }

    /// Starts the system move loop for Peek (dragging its header). Posted, so it begins after
    /// the current mouse handler returns.
    pub fn begin_peek_move(hwnd: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_MOVE, WM_SYSCOMMAND};
        unsafe {
            let _ = ReleaseCapture();
            // SC_MOVE | HTCAPTION: move with the mouse rather than the keyboard.
            let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_SYSCOMMAND, WPARAM(SC_MOVE as usize | 2), LPARAM(0));
        }
    }

    /// Starts the system sizing loop from an edge or corner (`WMSZ_*`: 1 left, 2 right, 3 top,
    /// 4 top-left, 5 top-right, 6 bottom, 7 bottom-left, 8 bottom-right).
    pub fn begin_peek_resize(hwnd: isize, edge: u32) {
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_SIZE, WM_SYSCOMMAND};
        unsafe {
            let _ = ReleaseCapture();
            let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_SYSCOMMAND, WPARAM(SC_SIZE as usize | edge as usize), LPARAM(0));
        }
    }

    /// Resizes Peek around its current center, kept on its monitor's work area (after the
    /// user moved it).
    pub fn resize_peek_in_place(hwnd: isize, width: i32, height: i32) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let hwnd = HWND(hwnd as *mut c_void);
        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return;
            }
        }
        let Some(work) = peek_work_area(hwnd.0 as isize) else { return };
        let width = width.clamp(1, (work.right - work.left).max(1));
        let height = height.clamp(1, (work.bottom - work.top).max(1));
        let x = ((rect.left + rect.right) / 2 - width / 2).clamp(work.left, work.right - width);
        let y = ((rect.top + rect.bottom) / 2 - height / 2).clamp(work.top, work.bottom - height);
        unsafe {
            let _ = SetWindowPos(hwnd, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
        repaint_peek_now(hwnd.0 as isize);
    }

    /// Covers the whole monitor the owner is on, taskbar included.
    pub fn fullscreen_peek_hwnd(hwnd: isize, owner: isize) {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
        use windows::Win32::UI::WindowsAndMessaging::*;
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe {
            let monitor = MonitorFromWindow(HWND(owner as *mut c_void), MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return;
            }
            let r = info.rcMonitor;
            let _ = SetWindowPos(HWND(hwnd as *mut c_void), None, r.left, r.top, r.right - r.left, r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
        repaint_peek_now(hwnd);
    }

    /// The owner's monitor in logical pixels (full screen), with its scale.
    pub fn peek_monitor_geometry(owner: isize) -> Option<(gpui_kit::Size<gpui_kit::Pixels>, f32)> {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe {
            let monitor = MonitorFromWindow(HWND(owner as *mut c_void), MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return None;
            }
            let dpi = GetDpiForWindow(HWND(owner as *mut c_void));
            if dpi == 0 {
                return None;
            }
            let scale = dpi as f32 / 96.;
            let r = info.rcMonitor;
            Some((gpui_kit::size(gpui_kit::px((r.right - r.left) as f32 / scale), gpui_kit::px((r.bottom - r.top) as f32 / scale)), scale))
        }
    }

    /// Lets DWM round a native top-level window with anti-aliased corners (Windows 11, radius
    /// matches `PEEK_CORNER_RADIUS`). A GDI window region would be a jagged 1-bit staircase.
    pub(crate) fn round_peek_hwnd(hwnd: HWND) {
        use windows::Win32::Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
        };
        unsafe {
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, std::mem::size_of_val(&corner) as u32);
            let border = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as _, std::mem::size_of_val(&border) as u32);
        }
    }

    /// Changes whenever any app writes to the clipboard.
    pub fn clipboard_sequence() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    // ---- file copy with progress -------------------------------------------------------

    struct CopyCtx<'a> {
        cancel: &'a AtomicBool,
        progress: &'a mut dyn FnMut(u64),
    }

    unsafe extern "system" fn copy_progress(
        _total: i64,
        transferred: i64,
        _stream_size: i64,
        _stream_transferred: i64,
        _stream: u32,
        _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
        _src: HANDLE,
        _dst: HANDLE,
        data: *const c_void,
    ) -> COPYPROGRESSROUTINE_PROGRESS {
        let ctx = unsafe { &mut *(data as *mut CopyCtx) };
        (ctx.progress)(transferred as u64);
        if ctx.cancel.load(Ordering::Relaxed) { PROGRESS_CANCEL } else { PROGRESS_CONTINUE }
    }

    /// Copies one file (keeping attributes and timestamps), overwriting `dst`, reporting
    /// bytes copied so far and stopping when `cancel` is set (partial output is removed).
    pub fn copy_file(
        src: &Path,
        dst: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> std::io::Result<()> {
        let (s, d) = (wide(src), wide(dst));
        let mut ctx = CopyCtx { cancel, progress };
        let r = unsafe {
            CopyFileExW(
                PCWSTR(s.as_ptr()),
                PCWSTR(d.as_ptr()),
                Some(copy_progress),
                Some(&mut ctx as *mut CopyCtx as *const c_void),
                None,
                COPYFILE_FLAGS(0),
            )
        };
        r.map_err(|e| std::io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32))
    }
}

// ---- non-Windows fallbacks ------------------------------------------------------------

#[cfg(not(windows))]
mod imp_fallback {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    pub fn init_process() {}
    pub fn background_io_priority() {}
    pub fn com_init_thread() {}
    pub fn logical_drive_mask() -> u32 {
        0
    }
    pub fn drive_kind(_: &Path) -> DriveKind {
        DriveKind::Fixed
    }
    pub fn drives() -> Vec<DriveInfo> {
        vec![DriveInfo {
            root: PathBuf::from("/"),
            label: String::new(),
            kind: DriveKind::Fixed,
            total: None,
            free: None,
            remote: None,
            connected: true,
        }]
    }
    pub fn lock_holders(_: &[PathBuf]) -> Vec<LockHolder> {
        Vec::new()
    }
    pub fn close_app(_: &LockHolder) -> Result<bool, String> {
        Err("Not supported on this platform.".into())
    }
    pub fn trim_memory() {}
    pub fn recycle_supported(_: &Path) -> bool {
        false
    }
    pub fn recycle(_: &Path) -> Result<(), String> {
        Err("The Recycle Bin isn't available on this platform.".into())
    }
    pub fn open_default(p: &Path) -> Result<(), String> {
        std::process::Command::new("xdg-open").arg(p).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn shell_open(t: &str) -> Result<(), String> {
        open_default(Path::new(t))
    }
    pub fn add_to_recent(_: &Path) {}
    pub fn activate_app_window(_: &str, _: Option<&Path>) -> bool {
        false
    }
    pub fn run_as_admin(t: &str) -> Result<(), String> {
        open_default(Path::new(t))
    }
    pub fn open_with(p: &Path) -> Result<(), String> {
        open_default(p)
    }
    pub fn show_properties(_: &Path) -> Result<(), String> {
        Err("Not supported on this platform.".into())
    }
    pub fn open_recycle_bin() {}
    pub fn open_in_explorer(_: &Path) {}
    pub fn reveal_in_explorer(_: &Path) {}
    pub fn set_clipboard_files(_: &[PathBuf], _: bool) -> Result<(), String> {
        Err("Not supported on this platform.".into())
    }
    pub fn clipboard_files() -> Option<(Vec<PathBuf>, bool)> {
        None
    }
    pub fn clipboard_has_files() -> bool {
        false
    }
    pub fn clear_clipboard() {}
    pub fn net_shares(_: &str) -> Result<Vec<String>, String> {
        Err("Not supported on this platform.".into())
    }
    pub fn modifier_keys() -> (bool, bool) {
        (false, false)
    }
    pub fn left_button_down() -> bool {
        false
    }
    pub fn start_drag_out(_: Vec<PathBuf>, on_ended: impl FnOnce() + Send + 'static, on_done: impl FnOnce() + Send + 'static) {
        on_ended();
        on_done()
    }
    pub fn move_file(src: &Path, dst: &Path, replace: bool) -> std::io::Result<()> {
        if !replace && dst.symlink_metadata().is_ok() {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
        }
        std::fs::rename(src, dst)
    }
    pub fn clipboard_sequence() -> u32 {
        0
    }
    pub fn file_id(_: &Path) -> Option<(u32, u64)> {
        None
    }
    pub fn type_name(_: &str) -> Option<String> {
        None
    }
    pub fn client_to_screen(_: &gpui_kit::Window, p: gpui_kit::Point<gpui_kit::Pixels>) -> (i32, i32) {
        (f32::from(p.x) as i32, f32::from(p.y) as i32)
    }

    pub fn pointer_over_client(window: &gpui_kit::Window, bounds: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
        bounds.contains(&window.mouse_position())
    }

    pub fn native_window_id(_: &gpui_kit::Window) -> isize { 0 }
    pub fn pick_folder(_: isize, _: &str, _: Option<&Path>) -> Option<PathBuf> { None }
    pub fn pick_file(_: isize, _: &str) -> Option<PathBuf> { None }
    pub fn own_peek_window(_: &gpui_kit::Window, _: isize) {}
    pub fn center_peek_hwnd(_: isize, _: isize, _: i32, _: i32) {}
    pub fn peek_display_geometry(_: isize) -> Option<(gpui_kit::Size<gpui_kit::Pixels>, f32)> { None }
    pub fn preview_image_pixel_bounds() -> Option<(u32, u32)> { None }
    pub fn show_peek_hwnd(_: isize) {}
    pub fn style_palette_window(_: &gpui_kit::Window) {}
    pub fn show_palette_hwnd(_: isize, _: f32, _: f32) {}
    pub fn replace_palette_hwnd(_: isize, _: f32, _: f32) {}
    pub fn resize_palette_hwnd(_: isize, _: f32, _: f32, _: f32) {}
    pub fn is_foreground(_: isize) -> bool { false }
    pub fn hide_peek_hwnd(_: isize) {}
    pub fn set_clipboard_image(_: &gpui_kit::RenderImage) -> Result<(), String> { Err("not supported".into()) }
    pub fn begin_peek_move(_: isize) {}
    pub fn begin_peek_resize(_: isize, _: u32) {}
    pub fn resize_peek_in_place(_: isize, _: i32, _: i32) {}
    pub fn fullscreen_peek_hwnd(_: isize, _: isize) {}
    pub fn peek_monitor_geometry(_: isize) -> Option<(gpui_kit::Size<gpui_kit::Pixels>, f32)> { None }
    pub fn drive_roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/")]
    }
    pub fn fixed_drive_roots() -> Vec<PathBuf> {
        drive_roots()
    }
    pub fn copy_file(src: &Path, dst: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64)) -> std::io::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = std::fs::copy(src, dst)?;
        progress(n);
        Ok(())
    }
}
#[cfg(not(windows))]
pub use imp_fallback::*;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    #[test]
    fn drag_data_object_offers_file_paths() {
        let t = TempDir::new("dragobj");
        let a = t.0.join("a.txt");
        let b = t.0.join("b");
        std::fs::write(&a, "x").unwrap();
        std::fs::create_dir(&b).unwrap();
        assert!(data_object_has_hdrop(&[a, b]));
    }

    #[test]
    fn drives_include_system_drive() {
        let drives = drives();
        let sys = std::env::var("SystemDrive").unwrap_or("C:".into()).to_uppercase();
        let d = drives.iter().find(|d| crate::fs::drive_label(&d.root) == sys).expect("system drive");
        assert_eq!(d.kind, DriveKind::Fixed);
        assert!(d.connected && d.total.unwrap() > 0 && d.free.is_some());
    }

    #[test]
    fn overlapping_drive_probes_share_results() {
        let sys = std::env::var("SystemDrive").unwrap_or("C:".into()).to_uppercase();
        let connected = |drives: &[DriveInfo]| drives.iter().any(|d| crate::fs::drive_label(&d.root) == sys && d.connected);
        let others: Vec<_> = (0..4).map(|_| std::thread::spawn(drives)).collect();
        assert!(connected(&drives()));
        for t in others {
            assert!(connected(&t.join().unwrap()), "a call overlapping another still sees the drive");
        }
    }

    /// Puts a small temp file in the real Recycle Bin; run explicitly with `--ignored`.
    #[test]
    #[ignore]
    fn recycle_bin_round_trip() {
        let t = TempDir::new("recycle");
        let f = t.0.join("recycle-me.txt");
        std::fs::write(&f, "bye").unwrap();
        assert!(recycle_supported(&f));
        recycle(&f).unwrap();
        assert!(!f.exists());
    }

    #[test]
    fn network_paths_never_recycle() {
        assert!(!recycle_supported(Path::new(r"\\server\share\file.txt")));
    }

    #[test]
    fn copy_file_reports_progress_and_cancels() {
        use std::sync::atomic::AtomicBool;
        let t = TempDir::new("copyfile");
        let (src, dst) = (t.0.join("src.bin"), t.0.join("dst.bin"));
        std::fs::write(&src, vec![7u8; 3 * 1024 * 1024]).unwrap();
        let mut last = 0;
        copy_file(&src, &dst, &AtomicBool::new(false), &mut |n| last = n).unwrap();
        assert_eq!(last, 3 * 1024 * 1024);
        assert_eq!(std::fs::read(&dst).unwrap().len(), 3 * 1024 * 1024);
        let dst2 = t.0.join("dst2.bin");
        let err = copy_file(&src, &dst2, &AtomicBool::new(true), &mut |_| {}).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(1235));
        assert!(!dst2.exists());
    }
}
