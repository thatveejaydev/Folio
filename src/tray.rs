//! The background agent: a hidden window on its own thread that owns the notification-area
//! (tray) icon and the global hotkey, and reports clicks and key presses to the UI thread.

use async_channel::Sender;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    /// Tray click or "Open Folio".
    Open,
    /// The hotkey or the tray's "Search" item.
    Search,
    Settings,
    Quit,
    /// Result of [`set_hotkey`]: `Err` holds a message for the user.
    HotkeyRegistered(Result<(), String>),
    /// Ctrl+G in another app's Open / Save dialog (its HWND): show Folio's folder there.
    DialogJump(isize),
}

/// Hotkey modifier bits (the same values as Windows' `MOD_*`).
pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

    use windows::Win32::Foundation::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{PCWSTR, w};

    const WM_TRAY: u32 = WM_APP + 1;
    const WM_SET_HOTKEY: u32 = WM_APP + 2;
    const WM_SET_TOOLTIP: u32 = WM_APP + 3;
    const HOTKEY_ID: i32 = 1;
    /// Ctrl+G, registered only while a file dialog is in front.
    const DIALOG_HOTKEY_ID: i32 = 2;
    const DIALOG_HOTKEY_VK: u32 = b'G' as u32;
    const ICON_ID: u32 = 1;

    const CMD_OPEN: usize = 1;
    const CMD_SEARCH: usize = 2;
    const CMD_SETTINGS: usize = 3;
    const CMD_QUIT: usize = 4;

    static AGENT: AtomicIsize = AtomicIsize::new(0);
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
    /// "Ctrl+G in file dialogs" is on.
    static DIALOG_JUMP: AtomicBool = AtomicBool::new(false);
    /// The file dialog Ctrl+G is registered for (0 = none).
    static DIALOG: AtomicIsize = AtomicIsize::new(0);

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    struct State {
        events: Sender<AgentEvent>,
        tooltip: String,
        hotkey_label: String,
        icon: HICON,
    }

    fn send(e: AgentEvent) {
        STATE.with(|s| {
            if let Some(s) = s.borrow().as_ref() {
                let _ = s.events.try_send(e);
            }
        });
    }

    fn copy_wide(dst: &mut [u16], s: &str) {
        let n = dst.len() - 1;
        for (i, c) in s.encode_utf16().take(n).chain(std::iter::once(0)).enumerate() {
            dst[i] = c;
        }
    }

    fn add_icon(hwnd: HWND) {
        STATE.with(|s| {
            let s = s.borrow();
            let Some(s) = s.as_ref() else { return };
            let mut data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
                uCallbackMessage: WM_TRAY,
                hIcon: s.icon,
                ..Default::default()
            };
            copy_wide(&mut data.szTip, &s.tooltip);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &data);
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
        });
    }

    fn update_tooltip(hwnd: HWND) {
        STATE.with(|s| {
            let s = s.borrow();
            let Some(s) = s.as_ref() else { return };
            let mut data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                uFlags: NIF_TIP | NIF_SHOWTIP,
                ..Default::default()
            };
            copy_wide(&mut data.szTip, &s.tooltip);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        });
    }

    fn show_menu(hwnd: HWND, x: i32, y: i32) {
        let search = STATE.with(|s| {
            let s = s.borrow();
            match s.as_ref().map(|s| s.hotkey_label.as_str()) {
                Some(k) if !k.is_empty() => format!("Quickdraw\t{k}"),
                _ => "Quickdraw".to_string(),
            }
        });
        let search: Vec<u16> = search.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, w!("Open Folio"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_SEARCH, PCWSTR(search.as_ptr()));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, w!("Settings"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("Quit Folio"));
            let _ = SetMenuDefaultItem(menu, CMD_OPEN as u32, 0);
            // Without this the menu doesn't close when clicking elsewhere.
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0, x, y, hwnd, None);
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            match cmd.0 as usize {
                CMD_OPEN => send(AgentEvent::Open),
                CMD_SEARCH => send(AgentEvent::Search),
                CMD_SETTINGS => send(AgentEvent::Settings),
                CMD_QUIT => send(AgentEvent::Quit),
                _ => {}
            }
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_TRAY => {
                // NOTIFYICON_VERSION_4: the event is in LOWORD(lparam), the anchor point in wparam.
                let event = (lparam.0 as u32) & 0xffff;
                let x = (wparam.0 & 0xffff) as i16 as i32;
                let y = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
                match event {
                    WM_CONTEXTMENU => show_menu(hwnd, x, y),
                    // NIN_SELECT (WM_USER) and NIN_KEYSELECT (NIN_SELECT | NINF_KEY).
                    0x400 | 0x401 => send(AgentEvent::Open),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => {
                send(AgentEvent::Search);
                LRESULT(0)
            }
            WM_HOTKEY if wparam.0 as i32 == DIALOG_HOTKEY_ID => {
                let dialog = DIALOG.load(Ordering::Relaxed);
                if dialog != 0 {
                    send(AgentEvent::DialogJump(dialog));
                }
                LRESULT(0)
            }
            WM_SET_HOTKEY => {
                let modifiers = (wparam.0 as u32) & 0xffff;
                let vk = lparam.0 as u32;
                unsafe {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                }
                if vk != 0 {
                    let ok = unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, HOT_KEY_MODIFIERS(modifiers) | MOD_NOREPEAT, vk) };
                    send(AgentEvent::HotkeyRegistered(ok.map_err(|_| {
                        "The shortcut is already used by another app (PowerToys Run, Flow Launcher, …).".to_string()
                    })));
                } else {
                    send(AgentEvent::HotkeyRegistered(Ok(())));
                }
                LRESULT(0)
            }
            WM_SET_TOOLTIP => {
                update_tooltip(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                remove_icon_for(hwnd);
                unsafe {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                    let _ = UnregisterHotKey(Some(hwnd), DIALOG_HOTKEY_ID);
                }
                DIALOG.store(0, Ordering::Relaxed);
                AGENT.store(0, Ordering::Release);
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                // Explorer restarted: the icon must be added again.
                add_icon(hwnd);
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Foreground changes: Ctrl+G is taken only while a file dialog is in front, so it never
    /// steals the key from other apps.
    unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
        let agent = AGENT.load(Ordering::Acquire);
        if agent == 0 {
            return;
        }
        let agent = HWND(agent as *mut c_void);
        let dialog = hwnd.0 as isize;
        let want = DIALOG_JUMP.load(Ordering::Relaxed) && crate::filedialog::is_file_dialog(dialog);
        let had = DIALOG.load(Ordering::Relaxed);
        if want && had == dialog {
            return;
        }
        unsafe {
            if had != 0 {
                let _ = UnregisterHotKey(Some(agent), DIALOG_HOTKEY_ID);
                DIALOG.store(0, Ordering::Relaxed);
            }
            if want && RegisterHotKey(Some(agent), DIALOG_HOTKEY_ID, HOT_KEY_MODIFIERS(MOD_CONTROL.0) | MOD_NOREPEAT, DIALOG_HOTKEY_VK).is_ok() {
                DIALOG.store(dialog, Ordering::Relaxed);
            }
        }
    }

    /// Turns Ctrl+G in file dialogs on or off (takes effect at the next foreground change).
    pub fn set_dialog_jump(on: bool) {
        DIALOG_JUMP.store(on, Ordering::Relaxed);
    }

    fn remove_icon_for(hwnd: HWND) {
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }

    /// The icon `build.rs` embeds as resource 1, at the notification area's size.
    fn app_icon() -> HICON {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
            // Not LR_SHARED: that could hand back the large copy GPUI already loaded.
            match LoadImageW(Some(instance.into()), PCWSTR(1 as _), IMAGE_ICON, w, h, LR_DEFAULTCOLOR) {
                Ok(icon) => HICON(icon.0),
                Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            }
        }
    }

    /// Starts the agent thread and shows the tray icon.
    pub fn start(events: Sender<AgentEvent>, tooltip: String) {
        std::thread::Builder::new()
            .name("folio-agent".into())
            .spawn(move || unsafe {
                let instance = GetModuleHandleW(None).unwrap_or_default();
                let class = w!("FolioAgent");
                let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
                RegisterClassW(&wc);
                TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
                // A hidden top-level window (not message-only) so it hears "TaskbarCreated".
                let Ok(hwnd) = CreateWindowExW(
                    WINDOW_EX_STYLE(0), class, w!("Folio"), WINDOW_STYLE(0), 0, 0, 0, 0, None, None, Some(instance.into()), None,
                ) else {
                    eprintln!("folio: couldn't create the tray window");
                    return;
                };
                STATE.with(|s| *s.borrow_mut() = Some(State { events, tooltip, hotkey_label: String::new(), icon: app_icon() }));
                AGENT.store(hwnd.0 as isize, Ordering::Release);
                add_icon(hwnd);
                // Out of context: called on this thread from its message loop.
                const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
                const WINEVENT_OUTOFCONTEXT: u32 = 0;
                let hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT);
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_SET_TOOLTIP {
                        // Carried in a leaked Box<(String, String)>: (tooltip, hotkey label).
                        let texts = Box::from_raw(msg.lParam.0 as *mut (String, String));
                        STATE.with(|s| {
                            if let Some(s) = s.borrow_mut().as_mut() {
                                (s.tooltip, s.hotkey_label) = *texts;
                            }
                        });
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if !hook.is_invalid() {
                    let _ = UnhookWinEvent(hook);
                }
            })
            .expect("spawn agent thread");
    }

    fn agent() -> Option<HWND> {
        // The window is created asynchronously; wait briefly for it on first use.
        for _ in 0..100 {
            let h = AGENT.load(Ordering::Acquire);
            if h != 0 {
                return Some(HWND(h as *mut c_void));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    }

    /// Registers the global hotkey (`vk == 0` removes it). The outcome arrives as
    /// [`AgentEvent::HotkeyRegistered`].
    pub fn set_hotkey(modifiers: u32, vk: u32) {
        if let Some(h) = agent() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_SET_HOTKEY, WPARAM(modifiers as usize), LPARAM(vk as isize));
            }
        }
    }

    /// Changes the icon's tooltip and the hotkey shown in its menu.
    pub fn set_texts(tooltip: String, hotkey_label: String) {
        if let Some(h) = agent() {
            let texts = Box::into_raw(Box::new((tooltip, hotkey_label)));
            unsafe {
                if PostMessageW(Some(h), WM_SET_TOOLTIP, WPARAM(0), LPARAM(texts as isize)).is_err() {
                    drop(Box::from_raw(texts));
                }
            }
        }
    }

    /// Removes the icon and hotkey and ends the agent thread.
    pub fn stop() {
        let h = AGENT.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn running() -> bool {
        AGENT.load(Ordering::Acquire) != 0
    }

    const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

    /// Adds or removes Folio from the programs Windows starts at sign-in (it starts in the
    /// background, without a window).
    pub fn set_autostart(enabled: bool) -> Result<(), String> {
        use windows::Win32::System::Registry::*;
        // The entry belongs to the installed Folio; a debug build must neither point it at
        // itself nor remove it.
        if cfg!(debug_assertions) {
            return Ok(());
        }
        unsafe {
            if enabled {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let command = format!("\"{}\" --background", exe.display());
                let data: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
                let err = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    RUN_KEY,
                    w!("Folio"),
                    REG_SZ.0,
                    Some(data.as_ptr() as *const c_void),
                    (data.len() * 2) as u32,
                );
                if err.is_err() { Err(format!("Couldn't add Folio to startup apps ({})", err.0)) } else { Ok(()) }
            } else {
                let err = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Folio"));
                if err.is_err() && err != ERROR_FILE_NOT_FOUND {
                    Err(format!("Couldn't remove Folio from startup apps ({})", err.0))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// The verb Folio adds to folders and drives (made their default when turned on).
    const VERB: &str = "openinfolio";
    const OWNED_CLASSES: [&str; 2] = [r"Software\Classes\Directory\shell", r"Software\Classes\Drive\shell"];
    /// Win+E (a new File Explorer window).
    const WIN_E_KEY: &str = r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn reg_set(key: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        use windows::Win32::System::Registry::*;
        let (key_w, data) = (wide(key), wide(value));
        let name_w = name.map(wide);
        let name_p = name_w.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
        let err = unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(key_w.as_ptr()), name_p, REG_SZ.0, Some(data.as_ptr() as *const c_void), (data.len() * 2) as u32)
        };
        if err.is_err() { Err(format!("Couldn't write {key} ({})", err.0)) } else { Ok(()) }
    }

    fn reg_get(key: &str) -> Option<String> {
        use windows::Win32::System::Registry::*;
        let key_w = wide(key);
        let mut buf = [0u16; 260];
        let mut size = (buf.len() * 2) as u32;
        let err = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key_w.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut size),
            )
        };
        if err.is_err() {
            return None;
        }
        let n = (size as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..n]))
    }

    fn reg_delete_tree(key: &str) {
        use windows::Win32::System::Registry::*;
        let key_w = wide(key);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(key_w.as_ptr()));
        }
    }

    fn reg_delete_default(key: &str) {
        use windows::Win32::System::Registry::*;
        let key_w = wide(key);
        unsafe {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(key_w.as_ptr()), PCWSTR::null());
        }
    }

    /// Makes folders, drives and Win+E open in Folio instead of File Explorer (per user, no
    /// admin rights), or undoes exactly that. Other apps' Open / Save dialogs aren't affected:
    /// they belong to those apps.
    pub fn set_default_file_manager(enabled: bool) -> Result<(), String> {
        // The entries belong to the installed Folio; a debug build must neither point them at
        // itself nor remove them.
        if cfg!(debug_assertions) {
            return Ok(());
        }
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe = exe.display();
            for shell in OWNED_CLASSES {
                let verb = format!(r"{shell}\{VERB}");
                reg_set(&verb, None, "Open in Folio")?;
                reg_set(&format!(r"{verb}\command"), None, &format!("\"{exe}\" \"%1\""))?;
                reg_set(shell, None, VERB)?;
            }
            let command = format!(r"{WIN_E_KEY}\shell\opennewwindow\command");
            reg_set(&command, None, &format!("\"{exe}\""))?;
            reg_set(&command, Some("DelegateExecute"), "")?;
        } else {
            remove_default_file_manager();
        }
        Ok(())
    }

    /// Undoes [`set_default_file_manager`] (also run by the uninstaller).
    pub fn remove_default_file_manager() {
        for shell in OWNED_CLASSES {
            // Only take back the default verb if it's still ours.
            if reg_get(shell).is_some_and(|v| v.eq_ignore_ascii_case(VERB)) {
                reg_delete_default(shell);
            }
            reg_delete_tree(&format!(r"{shell}\{VERB}"));
        }
        // The whole key is Folio's: Windows keeps this CLSID under HKLM, not HKCU.
        reg_delete_tree(WIN_E_KEY);
    }

    /// Removes the tray icon right away (before quitting, so no ghost icon is left behind).
    pub fn remove_icon() {
        let h = AGENT.load(Ordering::Acquire);
        if h != 0 {
            remove_icon_for(HWND(h as *mut c_void));
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn start(_: Sender<AgentEvent>, _: String) {}
    pub fn set_hotkey(_: u32, _: u32) {}
    pub fn set_texts(_: String, _: String) {}
    pub fn remove_icon() {}
    pub fn stop() {}
    pub fn running() -> bool {
        false
    }
    pub fn set_autostart(_: bool) -> Result<(), String> {
        Ok(())
    }
    pub fn set_default_file_manager(_: bool) -> Result<(), String> {
        Ok(())
    }
    pub fn set_dialog_jump(_: bool) {}
    pub fn remove_default_file_manager() {}
}

pub use imp::*;
