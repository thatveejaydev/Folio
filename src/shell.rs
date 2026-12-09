//! Native Windows Shell services: item icons and thumbnails, the Explorer context menu,
//! shortcuts (.lnk), "Open in Terminal" and the Recycle Bin (list / restore / purge).
//!
//! Everything that can block (shell icon handlers, thumbnails, network items) is meant to
//! be called from worker threads; the context menu runs on its own STA thread so the
//! shell's modal menu loop never re-enters the GPUI window procedure.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A straight-alpha BGRA bitmap (the format GPUI renders).
#[derive(Clone, Debug)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// What to fetch from an item's image factory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageMode {
    /// The item's icon (never reads file content for ordinary types).
    Icon,
    /// A thumbnail; `cache_only` avoids generating one (cloud placeholders / offline files).
    Thumbnail { cache_only: bool },
}

/// Shell stock icons used where probing the real item would block or download.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stock {
    Folder,
    Document,
    DriveFixed,
    DriveRemovable,
    DriveNet,
    DriveNetOffline,
    DriveCd,
    DriveRam,
    Server,
    Share,
    Link,
    RecycleBin,
}

/// Shell folders without a file system path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Special {
    ThisPc,
    RecycleBin,
    Network,
}

/// One item in the Recycle Bin (`$R…` data with its `$I…` record).
#[derive(Clone, Debug, PartialEq)]
pub struct RecycledItem {
    pub data: PathBuf,
    pub info: PathBuf,
    pub original: PathBuf,
    pub deleted: SystemTime,
    pub size: u64,
    pub is_dir: bool,
}

/// Parses a `$I` record: (original path, deletion time, size). Supports the Vista–8.1
/// (v1) and Windows 10+ (v2) layouts.
pub fn parse_recycle_info(b: &[u8]) -> Option<(PathBuf, SystemTime, u64)> {
    if b.len() < 24 {
        return None;
    }
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let version = u64_at(0);
    let size = u64_at(8);
    let filetime = u64_at(16);
    let units: Vec<u16> = match version {
        1 => b.get(24..24 + 520)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect(),
        2 => {
            let n = u32::from_le_bytes(b.get(24..28)?.try_into().ok()?) as usize;
            b.get(28..28 + n * 2)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
        }
        _ => return None,
    };
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let path = String::from_utf16(&units[..len]).ok()?;
    if path.is_empty() {
        return None;
    }
    // FILETIME: 100 ns intervals since 1601-01-01.
    let secs = (filetime / 10_000_000).checked_sub(11_644_473_600)?;
    let time = SystemTime::UNIX_EPOCH + std::time::Duration::new(secs, ((filetime % 10_000_000) * 100) as u32);
    Some((PathBuf::from(path), time, size))
}

/// The Recycle Bin item for `original` deleted at or after `since` (newest wins).
pub fn find_recycled(items: &[RecycledItem], original: &Path, since: SystemTime) -> Option<RecycledItem> {
    items
        .iter()
        .filter(|i| crate::fs::same_path_lexical(&i.original, original) && i.deleted >= since)
        .max_by_key(|i| i.deleted)
        .cloned()
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Ole::{OleFlushClipboard, OleInitialize, OleUninitialize};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{Interface, PCSTR, PCWSTR, PWSTR, w};

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        std::ffi::OsString::from_wide(&buf[..len]).to_string_lossy().into_owned()
    }

    // ---- bitmaps ---------------------------------------------------------------------

    unsafe fn hbitmap_pixels(hbm: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
        unsafe {
            let mut bm = BITMAP::default();
            if GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0 {
                return None;
            }
            let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
            if w <= 0 || h <= 0 || w > 4096 || h > 4096 {
                return None;
            }
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; (w * h * 4) as usize];
            let dc = GetDC(None);
            let lines = GetDIBits(dc, hbm, 0, h as u32, Some(buf.as_mut_ptr() as *mut c_void), &mut bi, DIB_RGB_COLORS);
            ReleaseDC(None, dc);
            (lines == h).then_some((w as u32, h as u32, buf))
        }
    }

    /// Bitmaps from the shell's image factory use premultiplied alpha; GPUI wants straight
    /// alpha. Bitmaps without any alpha are opaque.
    fn finish(w: u32, h: u32, mut px: Vec<u8>, premultiplied: bool) -> Bitmap {
        let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
        // Some handlers return straight alpha despite the docs: a color channel brighter
        // than its alpha can't be premultiplied, and un-premultiplying it would make
        // faint edge pixels glow.
        let premultiplied = premultiplied && !px.chunks_exact(4).any(|p| p[0] > p[3] || p[1] > p[3] || p[2] > p[3]);
        for p in px.chunks_exact_mut(4) {
            if !has_alpha {
                p[3] = 255;
            } else if premultiplied && p[3] != 0 && p[3] != 255 {
                let a = p[3] as u32;
                for c in &mut p[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Bitmap { width: w, height: h, bgra: px }
    }

    unsafe fn hicon_bitmap(hicon: HICON) -> Option<Bitmap> {
        unsafe {
            let mut ii = ICONINFO::default();
            GetIconInfo(hicon, &mut ii).ok()?;
            let color = if ii.hbmColor.is_invalid() { None } else { hbitmap_pixels(ii.hbmColor) };
            let mask = if ii.hbmMask.is_invalid() { None } else { hbitmap_pixels(ii.hbmMask) };
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
            }
            let (w, h, mut px) = color?;
            if !px.chunks_exact(4).any(|p| p[3] != 0) {
                // Old-style icon: transparency comes from the AND mask.
                match mask {
                    Some((mw, mh, m)) if mw == w && mh >= h => {
                        for i in 0..(w * h) as usize {
                            px[i * 4 + 3] = if m[i * 4] != 0 { 0 } else { 255 };
                        }
                    }
                    _ => px.chunks_exact_mut(4).for_each(|p| p[3] = 255),
                }
            }
            Some(Bitmap { width: w, height: h, bgra: px })
        }
    }

    /// An icon from the system image list at the size bucket nearest `px` (at least).
    fn sys_image(index: i32, px: u32) -> Option<Bitmap> {
        let list = if px <= 16 {
            SHIL_SMALL
        } else if px <= 32 {
            SHIL_LARGE
        } else if px <= 96 {
            SHIL_EXTRALARGE
        } else {
            SHIL_JUMBO
        };
        unsafe {
            let list: IImageList = SHGetImageList(list as i32).ok()?;
            let icon = list.GetIcon(index, ILD_TRANSPARENT.0).ok()?;
            let b = hicon_bitmap(icon);
            let _ = DestroyIcon(icon);
            b
        }
    }

    unsafe fn factory_image(f: &IShellItemImageFactory, px: u32, mode: ImageMode) -> Option<Bitmap> {
        let flags = match mode {
            ImageMode::Icon => SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
            ImageMode::Thumbnail { cache_only: false } => SIIGBF_THUMBNAILONLY,
            ImageMode::Thumbnail { cache_only: true } => SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY,
        };
        unsafe {
            let hbm = f.GetImage(SIZE { cx: px as i32, cy: px as i32 }, flags).ok()?;
            let pixels = hbitmap_pixels(hbm);
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            let (w, h, data) = pixels?;
            Some(finish(w, h, data, true))
        }
    }

    /// Whether Windows has a registered thumbnail handler (`IThumbnailProvider` or
    /// `IExtractImage`) for `ext` (case-insensitive, without leading dot), cached per
    /// extension. Reads the registry only (no disk access), so types whose thumbnails depend
    /// on individual file contents (`.mp3`, `.docx`, `.mp4`, `.bmp`) are never falsely
    /// suppressed, while non-thumbnailable types (`.rs`, `.dll`, `.json`) are skipped at once.
    pub fn has_thumbnail_handler(ext: &str) -> bool {
        if ext.is_empty() {
            return false;
        }
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
        let key = ext.to_ascii_lowercase();
        let cache = CACHE.get_or_init(Default::default);
        if let Some(&v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return v;
        }
        let dot_ext = wide(format!(".{key}"));
        let query = |iid: PCWSTR| -> bool {
            let mut len = 0u32;
            unsafe {
                AssocQueryStringW(
                    ASSOCF_INIT_IGNOREUNKNOWN,
                    ASSOCSTR_SHELLEXTENSION,
                    PCWSTR(dot_ext.as_ptr()),
                    iid,
                    None,
                    &mut len,
                )
                .is_ok()
                    && len > 1
            }
        };
        let has = query(w!("{e357fccd-a995-4576-b01f-234630154e96}"))
            || query(w!("{BB2E617C-0920-11d1-9A0B-00C04FC2D6C1}"));
        cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, has);
        has
    }

    /// The shell's own image for a real item: its icon (with folder customisation, file
    /// associations, .exe resources, drive types) or a thumbnail. Call off the UI thread.
    pub fn item_image(path: &Path, px: u32, mode: ImageMode) -> Option<Bitmap> {
        let w = wide(path);
        unsafe {
            let f: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
            factory_image(&f, px, mode)
        }
    }

    /// The icon Windows uses for a file type (by name / extension) without touching the
    /// disk: safe for cloud placeholders and offline items.
    pub fn type_image(name: &str, is_dir: bool, px: u32) -> Option<Bitmap> {
        let w = wide(name);
        let attrs = if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
        let mut info = SHFILEINFOW::default();
        let r = unsafe {
            SHGetFileInfoW(
                PCWSTR(w.as_ptr()),
                attrs,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            )
        };
        if r == 0 {
            return None;
        }
        sys_image(info.iIcon, px)
    }

    pub fn stock_image(which: Stock, px: u32) -> Option<Bitmap> {
        let id = match which {
            Stock::Folder => SIID_FOLDER,
            Stock::Document => SIID_DOCNOASSOC,
            Stock::DriveFixed => SIID_DRIVEFIXED,
            Stock::DriveRemovable => SIID_DRIVEREMOVE,
            Stock::DriveNet => SIID_DRIVENET,
            Stock::DriveNetOffline => SIID_DRIVENETDISABLED,
            Stock::DriveCd => SIID_DRIVECD,
            Stock::DriveRam => SIID_DRIVERAM,
            Stock::Server => SIID_SERVER,
            Stock::Share => SIID_SERVERSHARE,
            Stock::Link => SIID_LINK,
            Stock::RecycleBin => SIID_RECYCLER,
        };
        let mut info = SHSTOCKICONINFO { cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
        unsafe { SHGetStockIconInfo(id, SHGSI_SYSICONINDEX, &mut info) }.ok()?;
        sys_image(info.iSysImageIndex, px)
    }

    pub fn special_image(which: Special, px: u32) -> Option<Bitmap> {
        let id = match which {
            Special::ThisPc => FOLDERID_ComputerFolder,
            Special::RecycleBin => FOLDERID_RecycleBinFolder,
            Special::Network => FOLDERID_NetworkFolder,
        };
        unsafe {
            let f: IShellItemImageFactory = SHGetKnownFolderItem(&id, KF_FLAG_DEFAULT, None).ok()?;
            factory_image(&f, px, ImageMode::Icon)
        }
    }

    // ---- shortcuts & terminal ---------------------------------------------------------

    /// Creates a shortcut at `link` pointing to `target`, never overwriting an existing file
    /// (written to a staging name, then published with an exclusive rename).
    pub fn create_shortcut(target: &Path, link: &Path) -> Result<(), String> {
        crate::win::com_init_thread();
        let name = link.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let staging = link.with_file_name(format!("~{name}.{}.folio-partial", std::process::id()));
        let result = (|| -> windows::core::Result<()> {
            unsafe {
                let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let t = wide(target);
                sl.SetPath(PCWSTR(t.as_ptr()))?;
                if let Some(dir) = target.parent() {
                    let d = wide(dir);
                    let _ = sl.SetWorkingDirectory(PCWSTR(d.as_ptr()));
                }
                let pf: IPersistFile = sl.cast()?;
                let s = wide(&staging);
                pf.Save(PCWSTR(s.as_ptr()), true)
            }
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&staging);
            return Err(format!("Windows couldn't create the shortcut: {}", e.message()));
        }
        crate::win::move_file(&staging, link, false).map_err(|e| {
            let _ = std::fs::remove_file(&staging);
            if e.raw_os_error() == Some(80) || e.raw_os_error() == Some(183) {
                "An item with this name appeared meanwhile; nothing was overwritten.".to_string()
            } else {
                e.to_string()
            }
        })
    }

    /// Files and folders in Windows' Recent items (opened lately, in any app) with when each
    /// was last opened (seconds since 1970), newest first; at most `limit`. Targets are read
    /// from the shortcuts without resolving them, so no drive or share is touched. Call off
    /// the UI thread.
    pub fn recent_items(limit: usize) -> Vec<(PathBuf, u64)> {
        let Some(dir) = std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join(r"Microsoft\Windows\Recent")) else {
            return Vec::new();
        };
        let Ok(list) = std::fs::read_dir(&dir) else { return Vec::new() };
        let mut links: Vec<(PathBuf, u64)> = list
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                    return None;
                }
                let t = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                Some((p, t))
            })
            .collect();
        links.sort_by(|a, b| b.1.cmp(&a.1));
        links.truncate(limit);
        crate::win::com_init_thread();
        links
            .into_iter()
            .filter_map(|(lnk, t)| unsafe {
                let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
                let pf: IPersistFile = sl.cast().ok()?;
                let w = wide(&lnk);
                pf.Load(PCWSTR(w.as_ptr()), STGM_READ).ok()?;
                let mut buf = [0u16; 1024];
                sl.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
                let target = from_wide(&buf);
                (!target.is_empty()).then(|| (PathBuf::from(target), t))
            })
            .collect()
    }

    /// Opens a terminal in `dir`: Windows Terminal when installed, else PowerShell, else
    /// cmd. The folder is passed as the working directory (never through a command line),
    /// so no characters in it are interpreted.
    pub fn open_terminal(dir: &Path) -> Result<&'static str, String> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        const CREATE_NEW_CONSOLE: u32 = 0x10;
        let alias = dirs::data_local_dir().map(|d| d.join(r"Microsoft\WindowsApps\wt.exe"));
        if let Some(wt) = alias.filter(|p| p.symlink_metadata().is_ok()) {
            if Command::new(wt).args(["-d", "."]).current_dir(dir).spawn().is_ok() {
                return Ok("Windows Terminal");
            }
        }
        for (exe, name) in [("pwsh.exe", "PowerShell"), ("powershell.exe", "Windows PowerShell"), ("cmd.exe", "Command Prompt")] {
            if Command::new(exe).current_dir(dir).creation_flags(CREATE_NEW_CONSOLE).spawn().is_ok() {
                return Ok(name);
            }
        }
        Err("No terminal could be started (Windows Terminal, PowerShell and cmd all failed).".into())
    }

    // ---- native context menu ------------------------------------------------------------

    pub enum MenuTarget {
        Items(Vec<PathBuf>),
        Background(PathBuf),
    }

    thread_local! {
        static MENU: RefCell<(Option<IContextMenu2>, Option<IContextMenu3>)> = const { RefCell::new((None, None)) };
    }

    unsafe extern "system" fn owner_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let handled = MENU.with(|m| {
            let m = m.borrow();
            if !matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR | WM_MENUSELECT) {
                return None;
            }
            unsafe {
                if let Some(cm3) = &m.1 {
                    let mut r = LRESULT(0);
                    if cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut r)).is_ok() {
                        return Some(r);
                    }
                } else if let Some(cm2) = &m.0 {
                    if cm2.HandleMenuMsg(msg, wp, lp).is_ok() {
                        return Some(LRESULT(0));
                    }
                }
            }
            None
        });
        handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
    }

    unsafe fn owner_window(x: i32, y: i32) -> Option<HWND> {
        unsafe {
            let inst = GetModuleHandleW(None).ok()?;
            let class = w!("FolioShellMenuOwner");
            let wc = WNDCLASSW { lpfnWndProc: Some(owner_proc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc); // fails harmlessly if already registered
            CreateWindowExW(WS_EX_TOOLWINDOW, class, w!(""), WS_POPUP, x, y, 1, 1, None, None, Some(inst.into()), None).ok()
        }
    }

    unsafe fn parse(path: &Path) -> Result<*mut ITEMIDLIST, String> {
        let w = wide(path);
        let mut pidl = std::ptr::null_mut();
        unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None) }
            .map_err(|e| format!("Windows can't find \"{}\": {}", path.display(), e.message()))?;
        Ok(pidl)
    }

    unsafe fn build_menu(target: &MenuTarget, hwnd: HWND) -> Result<(IContextMenu, Vec<*mut ITEMIDLIST>), String> {
        unsafe {
            match target {
                MenuTarget::Items(paths) => {
                    let parent = paths[0].parent().map(Path::to_path_buf);
                    if paths.iter().any(|p| p.parent().map(Path::to_path_buf) != parent) {
                        return Err("Windows' menu needs items from the same folder. Select items in one folder and try again.".into());
                    }
                    let mut pidls = Vec::new();
                    for p in paths {
                        match parse(p) {
                            Ok(x) => pidls.push(x),
                            Err(e) => {
                                pidls.into_iter().for_each(|x| ILFree(Some(x)));
                                return Err(e);
                            }
                        }
                    }
                    let folder: IShellFolder = match SHBindToParent(pidls[0], None) {
                        Ok(f) => f,
                        Err(e) => {
                            pidls.into_iter().for_each(|x| ILFree(Some(x)));
                            return Err(e.message().to_string());
                        }
                    };
                    let children: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| ILFindLastID(*p) as *const _).collect();
                    match folder.GetUIObjectOf::<IContextMenu>(hwnd, &children, None) {
                        Ok(cm) => Ok((cm, pidls)),
                        Err(e) => {
                            pidls.into_iter().for_each(|x| ILFree(Some(x)));
                            Err(e.message().to_string())
                        }
                    }
                }
                MenuTarget::Background(dir) => {
                    let pidl = parse(dir)?;
                    let folder: windows::core::Result<IShellFolder> = SHBindToObject(None, pidl, None);
                    let cm = folder.and_then(|f| f.CreateViewObject::<IContextMenu>(hwnd));
                    match cm {
                        Ok(cm) => Ok((cm, vec![pidl])),
                        Err(e) => {
                            ILFree(Some(pidl));
                            Err(e.message().to_string())
                        }
                    }
                }
            }
        }
    }

    /// Shows Windows' own context menu (with shell extensions: Send to, archive tools, …)
    /// at screen position `(x, y)` on a dedicated STA thread, and runs the chosen command
    /// there. `done` receives `Ok(Some(verb))` for a command Folio should handle itself
    /// (currently "rename"), `Ok(None)` otherwise, or an explanation on failure.
    pub fn show_shell_menu(target: MenuTarget, x: i32, y: i32, extended: bool, done: impl FnOnce(Result<Option<String>, String>) + Send + 'static) {
        std::thread::spawn(move || unsafe {
            let _ = OleInitialize(None);
            let result = (|| -> Result<Option<String>, String> {
                let hwnd = owner_window(x, y).ok_or("Windows couldn't create the menu window.")?;
                let (cm, pidls) = match build_menu(&target, hwnd) {
                    Ok(x) => x,
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                };
                MENU.with(|m| *m.borrow_mut() = (cm.cast().ok(), cm.cast().ok()));
                let menu = CreatePopupMenu().map_err(|e| e.message().to_string())?;
                let flags = CMF_NORMAL | if extended { CMF_EXTENDEDVERBS } else { 0 };
                let hr = cm.QueryContextMenu(menu, 0, 1, 0x7FFF, flags);
                let mut out = Ok(None);
                if hr.is_err() {
                    out = Err(format!("Windows couldn't build the menu: {}", windows::core::Error::from(hr).message()));
                } else if GetMenuItemCount(Some(menu)) <= 0 {
                    out = Err("Windows offers no commands here (shell menus may be restricted by policy).".into());
                } else {
                    let _ = SetForegroundWindow(hwnd);
                    let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, x, y, hwnd, None).0;
                    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                    if cmd > 0 {
                        let id = (cmd - 1) as usize;
                        let mut verb = [0u16; 64];
                        let _ = cm.GetCommandString(id, GCS_VERBW, None, windows::core::PSTR(verb.as_mut_ptr() as *mut u8), verb.len() as u32);
                        let verb = from_wide(&verb);
                        if verb.eq_ignore_ascii_case("rename") {
                            out = Ok(Some("rename".into()));
                        } else {
                            let info = CMINVOKECOMMANDINFOEX {
                                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                                fMask: 0x4000 /* CMIC_MASK_UNICODE */ | 0x2000_0000 /* CMIC_MASK_PTINVOKE */,
                                hwnd,
                                lpVerb: PCSTR(id as *const u8),
                                lpVerbW: PCWSTR(id as *const u16),
                                nShow: SW_SHOWNORMAL.0,
                                ptInvoke: POINT { x, y },
                                ..Default::default()
                            };
                            if let Err(e) = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO) {
                                let code = e.code().0 as u32 & 0xFFFF;
                                if code != 1223 {
                                    out = Err(format!("The command failed: {}", e.message()));
                                }
                            }
                            // Serve anything the command left on this thread (clipboard data,
                            // late window messages) before the thread goes away.
                            let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
                            let mut msg = MSG::default();
                            while std::time::Instant::now() < until {
                                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                    let _ = TranslateMessage(&msg);
                                    DispatchMessageW(&msg);
                                }
                                std::thread::sleep(std::time::Duration::from_millis(15));
                            }
                            let _ = OleFlushClipboard();
                        }
                    }
                }
                let _ = DestroyMenu(menu);
                MENU.with(|m| *m.borrow_mut() = (None, None));
                drop(cm);
                pidls.into_iter().for_each(|p| ILFree(Some(p)));
                let _ = DestroyWindow(hwnd);
                out
            })();
            OleUninitialize();
            done(result);
        });
    }

    // ---- Recycle Bin ----------------------------------------------------------------------

    /// The current user's SID ("S-1-5-21-…"), which names their Recycle Bin folders.
    pub fn user_sid() -> Option<String> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
            let mut len = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
            let mut buf = vec![0u8; len as usize];
            let ok = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut c_void), len, &mut len).is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return None;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut s).ok()?;
            let out = s.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(s.0 as *mut c_void)));
            out
        }
    }

    /// Items in the current user's Recycle Bin on every fixed drive. Reads only the small
    /// `$I` records (never the recycled data).
    pub fn recycle_bin_items() -> Vec<RecycledItem> {
        let Some(sid) = user_sid() else { return Vec::new() };
        let mut out = Vec::new();
        for root in crate::win::drive_roots() {
            if crate::win::drive_kind(&root) != crate::fs::DriveKind::Fixed {
                continue;
            }
            let bin = root.join("$Recycle.Bin").join(&sid);
            let Ok(rd) = std::fs::read_dir(&bin) else { continue };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(rest) = name.strip_prefix("$I") else { continue };
                let data = bin.join(format!("$R{rest}"));
                let Ok(dmd) = data.symlink_metadata() else { continue };
                let Ok(bytes) = std::fs::read(e.path()) else { continue };
                if let Some((original, deleted, size)) = parse_recycle_info(&bytes) {
                    out.push(RecycledItem { data, info: e.path(), original, deleted, size, is_dir: dmd.is_dir() });
                }
            }
        }
        out
    }

    fn notify_dir(dir: &Path) {
        let w = wide(dir);
        unsafe { SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, Some(w.as_ptr() as *const c_void), None) };
    }

    /// Puts a recycled item back where it was deleted from. Never overwrites: if something
    /// exists at the original path, nothing changes and the reason is returned.
    pub fn restore_recycled(item: &RecycledItem) -> Result<PathBuf, String> {
        if item.data.symlink_metadata().is_err() {
            return Err("It's no longer in the Recycle Bin.".into());
        }
        if item.original.symlink_metadata().is_ok() {
            return Err(format!(
                "\"{}\" exists again at the original location. Rename or move that item first; nothing was overwritten.",
                item.original.display()
            ));
        }
        if let Some(parent) = item.original.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("The original folder couldn't be recreated: {e}"))?;
        }
        crate::win::move_file(&item.data, &item.original, false).map_err(|e| match e.raw_os_error() {
            Some(80) | Some(183) => "An item appeared at the original location; nothing was overwritten.".to_string(),
            Some(5) => "Access denied.".to_string(),
            _ => e.to_string(),
        })?;
        let _ = std::fs::remove_file(&item.info);
        if let Some(bin) = item.info.parent() {
            notify_dir(bin);
        }
        if let Some(parent) = item.original.parent() {
            notify_dir(parent);
        }
        Ok(item.original.clone())
    }

    /// Permanently deletes a recycled item (data and record).
    pub fn purge_recycled(item: &RecycledItem) -> Result<(), String> {
        let r = if item.is_dir { std::fs::remove_dir_all(&item.data) } else { std::fs::remove_file(&item.data) };
        r.map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&item.info);
        if let Some(bin) = item.info.parent() {
            notify_dir(bin);
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn _unused(_: FILE_FLAGS_AND_ATTRIBUTES) {}
}

#[cfg(not(windows))]
mod imp_fallback {
    use super::*;
    pub fn recent_items(_: usize) -> Vec<(PathBuf, u64)> {
        Vec::new()
    }
    pub fn has_thumbnail_handler(_: &str) -> bool {
        false
    }
    pub fn item_image(_: &Path, _: u32, _: ImageMode) -> Option<Bitmap> {
        None
    }
    pub fn type_image(_: &str, _: bool, _: u32) -> Option<Bitmap> {
        None
    }
    pub fn stock_image(_: Stock, _: u32) -> Option<Bitmap> {
        None
    }
    pub fn special_image(_: Special, _: u32) -> Option<Bitmap> {
        None
    }
    pub fn create_shortcut(_: &Path, _: &Path) -> Result<(), String> {
        Err("Not supported on this platform.".into())
    }
    pub fn open_terminal(dir: &Path) -> Result<&'static str, String> {
        std::process::Command::new("x-terminal-emulator").current_dir(dir).spawn().map(|_| "Terminal").map_err(|e| e.to_string())
    }
    pub enum MenuTarget {
        Items(Vec<PathBuf>),
        Background(PathBuf),
    }
    pub fn show_shell_menu(_: MenuTarget, _: i32, _: i32, _: bool, done: impl FnOnce(Result<Option<String>, String>) + Send + 'static) {
        done(Err("Not supported on this platform.".into()))
    }
    pub fn recycle_bin_items() -> Vec<RecycledItem> {
        Vec::new()
    }
    pub fn restore_recycled(_: &RecycledItem) -> Result<PathBuf, String> {
        Err("Not supported on this platform.".into())
    }
    pub fn purge_recycled(_: &RecycledItem) -> Result<(), String> {
        Err("Not supported on this platform.".into())
    }
}
#[cfg(not(windows))]
pub use imp_fallback::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads this machine's Recent items: `cargo test recent_items_read -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn recent_items_read() {
        let items = recent_items(500);
        println!("{} recent items; newest: {:#?}", items.len(), &items[..items.len().min(5)]);
        assert!(items.windows(2).all(|w| w[0].1 >= w[1].1), "newest first");
    }

    fn record_v2(path: &str, size: u64, filetime: u64) -> Vec<u8> {
        let units: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut b = Vec::new();
        b.extend(2u64.to_le_bytes());
        b.extend(size.to_le_bytes());
        b.extend(filetime.to_le_bytes());
        b.extend((units.len() as u32).to_le_bytes());
        units.iter().for_each(|u| b.extend(u.to_le_bytes()));
        b
    }

    #[test]
    fn parses_recycle_records() {
        // 2026-01-01T00:00:00Z as FILETIME.
        let ft = (1_767_225_600u64 + 11_644_473_600) * 10_000_000;
        let (p, t, size) = parse_recycle_info(&record_v2(r"C:\Users\me\notes.txt", 42, ft)).unwrap();
        assert_eq!(p, PathBuf::from(r"C:\Users\me\notes.txt"));
        assert_eq!(size, 42);
        assert_eq!(t, SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_767_225_600));
        // v1: fixed 260-character path field.
        let mut v1 = Vec::new();
        v1.extend(1u64.to_le_bytes());
        v1.extend(7u64.to_le_bytes());
        v1.extend(ft.to_le_bytes());
        let mut field = [0u16; 260];
        for (i, u) in r"D:\x.bin".encode_utf16().enumerate() {
            field[i] = u;
        }
        field.iter().for_each(|u| v1.extend(u.to_le_bytes()));
        assert_eq!(parse_recycle_info(&v1).unwrap().0, PathBuf::from(r"D:\x.bin"));
        assert!(parse_recycle_info(&[0u8; 10]).is_none());
        assert!(parse_recycle_info(&record_v2("", 0, ft)).is_none());
    }

    #[test]
    fn finds_the_newest_matching_recycled_item() {
        let t0 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        let mk = |orig: &str, secs: u64, data: &str| RecycledItem {
            data: PathBuf::from(data),
            info: PathBuf::from(data.replace("$R", "$I")),
            original: PathBuf::from(orig),
            deleted: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs),
            size: 0,
            is_dir: false,
        };
        let items = vec![mk(r"C:\a.txt", 900, r"C:\$R1"), mk(r"C:\A.TXT", 1100, r"C:\$R2"), mk(r"C:\a.txt", 1200, r"C:\$R3"), mk(r"C:\b.txt", 1300, r"C:\$R4")];
        assert_eq!(find_recycled(&items, Path::new(r"c:\a.txt"), t0).unwrap().data, PathBuf::from(r"C:\$R3"));
        assert!(find_recycled(&items, Path::new(r"C:\a.txt"), t0 + std::time::Duration::from_secs(500)).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn native_icons_type_names_and_shortcuts() {
        crate::win::com_init_thread();
        let exe = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap_or(r"C:\Windows".into())).join("explorer.exe");
        let b = item_image(&exe, 32, ImageMode::Icon).expect("explorer.exe icon");
        assert!(b.width >= 32 && b.bgra.len() == (b.width * b.height * 4) as usize);
        assert!(b.bgra.chunks_exact(4).any(|p| p[3] > 0), "icon has visible pixels");
        assert!(b.bgra.chunks_exact(4).any(|p| p[3] == 0), "icon keeps its transparency");
        let t = type_image("file.txt", false, 16).expect("type icon");
        assert!(t.width >= 16);
        assert!(stock_image(Stock::Folder, 48).is_some());
        assert!(special_image(Special::ThisPc, 16).is_some());
        assert!(crate::win::type_name("txt").is_some_and(|s| !s.is_empty()));
        let dir = crate::fs::tests::TempDir::new("lnk");
        let target = dir.0.join("target.txt");
        std::fs::write(&target, "x").unwrap();
        let link = dir.0.join("target.txt - Shortcut.lnk");
        create_shortcut(&target, &link).unwrap();
        assert!(std::fs::metadata(&link).unwrap().len() > 0);
        let before = std::fs::read(&link).unwrap();
        assert!(create_shortcut(&dir.0.join("other.txt"), &link).is_err(), "never overwrites");
        assert_eq!(std::fs::read(&link).unwrap(), before);
        assert!(std::fs::read_dir(&dir.0).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".folio-partial")));
    }

    /// Recycles a temp file for real and restores it; run with `--ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn recycle_and_restore_round_trip() {
        let t = crate::fs::tests::TempDir::new("restore");
        let f = t.0.join("restore-me.txt");
        std::fs::write(&f, "hello").unwrap();
        let since = SystemTime::now() - std::time::Duration::from_secs(2);
        crate::win::recycle(&f).unwrap();
        assert!(!f.exists());
        let item = find_recycled(&recycle_bin_items(), &f, since).expect("recycled item");
        std::fs::write(&f, "in the way").unwrap();
        assert!(restore_recycled(&item).is_err(), "never overwrites");
        std::fs::remove_file(&f).unwrap();
        assert_eq!(restore_recycled(&item).unwrap(), f);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "hello");
    }
}
