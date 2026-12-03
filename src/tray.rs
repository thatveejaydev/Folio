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
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

    use windows::Win32::Foundation::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{PCWSTR, w};

    const WM_TRAY: u32 = WM_APP + 1;
    const WM_SET_HOTKEY: u32 = WM_APP + 2;
    const WM_SET_TOOLTIP: u32 = WM_APP + 3;
    const HOTKEY_ID: i32 = 1;
    const ICON_ID: u32 = 1;

    const CMD_OPEN: usize = 1;
    const CMD_SEARCH: usize = 2;
    const CMD_SETTINGS: usize = 3;
    const CMD_QUIT: usize = 4;

    static AGENT: AtomicIsize = AtomicIsize::new(0);
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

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
                }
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
}

pub use imp::*;
