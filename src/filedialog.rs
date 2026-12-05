//! Other apps' Open / Save dialogs (the Windows common file dialog). The dialog runs inside the
//! app that opened it, so Folio can't replace it; it can only steer it: put a folder in the
//! dialog's file name box and press Open, which makes the dialog go there.

use std::path::Path;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::time::Duration;

    use windows::Win32::Foundation::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::BOOL;

    /// The dialog's file name box: a ComboBoxEx with this ID in Open dialogs, a combo box /
    /// edit with the second one in Save dialogs.
    const NAME_IDS: [i32; 2] = [1148, 1001];
    /// How long a message to the other app may take (it may be busy or hung).
    const SEND_TIMEOUT_MS: u32 = 2000;

    fn class(hwnd: HWND) -> String {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        out.push(hwnd);
        true.into()
    }

    /// Every window inside `parent`, at any depth.
    fn descendants(parent: HWND) -> Vec<HWND> {
        let mut out: Vec<HWND> = Vec::new();
        unsafe {
            let _ = EnumChildWindows(Some(parent), Some(collect), LPARAM(&mut out as *mut _ as isize));
        }
        out
    }

    fn name_edit(dialog: HWND) -> Option<HWND> {
        let kids = descendants(dialog);
        for id in NAME_IDS {
            for &k in &kids {
                if unsafe { GetDlgCtrlID(k) } != id {
                    continue;
                }
                match class(k).as_str() {
                    "Edit" => return Some(k),
                    "ComboBoxEx32" | "ComboBox" => {
                        if let Some(e) = descendants(k).into_iter().find(|&c| class(c) == "Edit") {
                            return Some(e);
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Option<usize> {
        let mut result = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(hwnd, msg, WPARAM(wparam), LPARAM(lparam), SMTO_ABORTIFHUNG, SEND_TIMEOUT_MS, Some(&mut result))
        };
        (ok.0 != 0).then_some(result)
    }

    fn get_text(hwnd: HWND) -> Option<String> {
        let len = send(hwnd, WM_GETTEXTLENGTH, 0, 0)?;
        let mut buf = vec![0u16; len + 1];
        let n = send(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)?;
        Some(String::from_utf16_lossy(&buf[..n.min(len)]))
    }

    fn set_text(hwnd: HWND, text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        send(hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize).is_some_and(|r| r != 0)
    }

    /// Tells the user a Ctrl+G did nothing.
    pub fn beep() {
        unsafe {
            let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_OK);
        }
    }

    /// Whether `hwnd` is an Open / Save / folder-picker dialog Folio can steer.
    pub fn is_file_dialog(hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        let dialog = HWND(hwnd as *mut c_void);
        if class(dialog) != "#32770" {
            return false;
        }
        let shell_view = descendants(dialog).into_iter().any(|k| matches!(class(k).as_str(), "DirectUIHWND" | "SHELLDLL_DefView"));
        shell_view && name_edit(dialog).is_some()
    }

    /// The foreground window, if it's a file dialog.
    pub fn foreground_dialog() -> Option<isize> {
        let hwnd = unsafe { GetForegroundWindow() }.0 as isize;
        is_file_dialog(hwnd).then_some(hwnd)
    }

    /// Makes the dialog show `dir`. With `name`, that goes in the file name box afterwards;
    /// otherwise whatever was typed there (a Save dialog's suggested name) is put back.
    /// Nothing is confirmed: the user still presses Open / Save. Blocks briefly; call it off
    /// the UI thread.
    pub fn navigate(dialog: isize, dir: &Path, name: Option<&str>) -> Result<(), String> {
        let dialog = HWND(dialog as *mut c_void);
        if !unsafe { IsWindow(Some(dialog)) }.as_bool() {
            return Err("The dialog has closed.".into());
        }
        let edit = name_edit(dialog).ok_or("That dialog has no file name box.")?;
        let old = get_text(edit).unwrap_or_default();
        let target = dir.display().to_string();
        if !set_text(edit, &target) {
            // Typically an app running as administrator, which Windows shields from Folio.
            return Err("Windows didn't let Folio change that dialog.".into());
        }
        unsafe {
            let _ = SetForegroundWindow(dialog);
        }
        // "Open" with a folder in the box goes to that folder (BN_CLICKED is 0).
        let ok_button = unsafe { GetDlgItem(Some(dialog), IDOK.0) }.map(|h| h.0 as isize).unwrap_or(0);
        send(dialog, WM_COMMAND, IDOK.0 as usize, ok_button);
        // The dialog empties the box once it has moved; then restore it.
        for _ in 0..40 {
            if get_text(edit).is_none_or(|t| t != target) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let restore = name.map(str::to_string).unwrap_or(old);
        if unsafe { IsWindow(Some(edit)) }.as_bool() {
            set_text(edit, &restore);
        }
        Ok(())
    }

    unsafe extern "system" fn collect_top(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        out.push(hwnd.0 as isize);
        true.into()
    }

    /// Which of `hwnds` (top-level windows) is highest in the z-order, i.e. was used last.
    pub fn topmost_of(hwnds: &[isize]) -> Option<usize> {
        let mut order: Vec<isize> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(collect_top), LPARAM(&mut order as *mut _ as isize));
        }
        order.iter().find_map(|h| hwnds.iter().position(|x| x == h))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn is_file_dialog(_: isize) -> bool {
        false
    }
    pub fn foreground_dialog() -> Option<isize> {
        None
    }
    pub fn navigate(_: isize, _: &Path, _: Option<&str>) -> Result<(), String> {
        Err("not supported".into())
    }
    pub fn topmost_of(_: &[isize]) -> Option<usize> {
        None
    }
    pub fn beep() {}
}

pub use imp::*;

/// Sends a path to a dialog: a folder is shown, a file's folder is shown with its name in
/// the file name box.
pub fn send_path(dialog: isize, path: &Path, is_dir: bool) -> Result<(), String> {
    if is_dir {
        return navigate(dialog, path, None);
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("That item has no folder.".into());
    };
    navigate(dialog, dir, Some(&name.to_string_lossy()))
}
