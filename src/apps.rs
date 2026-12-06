//! Installed apps for the search palette: everything in the Start menu's "All apps" list
//! (desktop programs and Store apps), read from the shell's Applications folder
//! (`shell:AppsFolder`), the same source the Start menu uses.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    /// The item's parsing name in `shell:AppsFolder`: an AppUserModelID for Store and most
    /// desktop apps, or a (known-folder) path.
    pub id: String,
    /// The program or shortcut target, when Windows knows it ("Open file location").
    pub target: Option<PathBuf>,
}

impl App {
    /// What to launch: works for both Store and desktop apps.
    pub fn launch_path(&self) -> String {
        format!(r"shell:AppsFolder\{}", self.id)
    }

    /// Key for launch counts.
    pub fn key(&self) -> String {
        format!("app:{}", self.id.to_lowercase())
    }
}

/// Programs that run other things (scripts, consoles, control panels, Store apps): a window of
/// one says nothing about which app it belongs to.
const HOSTS: &[&str] = &[
    "explorer.exe", "rundll32.exe", "mmc.exe", "msiexec.exe", "dllhost.exe", "applicationframehost.exe", "conhost.exe",
    "cmd.exe", "java.exe", "javaw.exe", "python.exe", "pythonw.exe", "py.exe", "pyw.exe", "wscript.exe", "cscript.exe",
    "mshta.exe", "update.exe",
];

/// How Quickdraw recognises an app's open windows (to bring one forward rather than start
/// another copy). Deliberately strict: when unsure, it doesn't match and the app is launched.
#[derive(Clone, Debug)]
pub struct WindowMatch {
    id: String,
    /// The program whose windows count, for apps Windows doesn't know by AppUserModelID.
    exe: Option<PathBuf>,
}

impl WindowMatch {
    /// `exe`: the program the Start menu entry runs; `has_args`: whether it's run with
    /// arguments (then it may be one of several entries sharing a program, so it isn't used).
    pub fn new(id: &str, exe: Option<PathBuf>, has_args: bool) -> Self {
        let exe = exe.filter(|p| {
            !has_args
                && p.is_absolute()
                && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                && p.file_name().is_some_and(|n| !HOSTS.iter().any(|h| n.to_string_lossy().eq_ignore_ascii_case(h)))
        });
        WindowMatch { id: id.to_string(), exe }
    }

    /// Whether a window belongs to the app. `aumid`: the window's (or its packaged process's)
    /// AppUserModelID; a window with one belongs only to that app. `image`: its program.
    pub fn matches(&self, aumid: Option<&str>, image: Option<&Path>) -> bool {
        match aumid {
            Some(a) => a.eq_ignore_ascii_case(&self.id),
            None => matches!((&self.exe, image), (Some(e), Some(i)) if crate::fs::same_path_lexical(e, i)),
        }
    }
}

/// Lower-case initials of the words in a name: "Visual Studio Code" -> "vsc".
pub fn initials(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Entries that are uninstallers, help files or web links rather than apps.
fn is_noise(name: &str, id: &str) -> bool {
    let n = name.to_lowercase();
    let i = id.to_lowercase();
    n.starts_with("uninstall") || n.contains(" uninstall") || i.ends_with(".url") || i.ends_with(".chm") || i.ends_with(".txt") || i.ends_with(".pdf")
        || i.starts_with("http://") || i.starts_with("https://")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::*;
    use windows::core::GUID;

    /// `System.Link.TargetParsingPath`.
    const PKEY_LINK_TARGET: PROPERTYKEY =
        PROPERTYKEY { fmtid: GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25), pid: 2 };

    fn take_string(p: windows::core::PWSTR) -> Option<String> {
        if p.is_null() {
            return None;
        }
        unsafe {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        }
    }

    /// Lists the apps. Slow-ish (tens of milliseconds) and needs COM: call off the UI thread.
    pub fn list() -> Vec<App> {
        crate::win::com_init_thread();
        let mut out = Vec::new();
        unsafe {
            let Ok(folder) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) else { return out };
            let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return out };
            loop {
                let mut got = [None];
                let mut fetched = 0;
                if items.Next(&mut got, Some(&mut fetched)).is_err() || fetched == 0 {
                    break;
                }
                let Some(item) = got[0].take() else { break };
                let Some(name) = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok().and_then(take_string) else { continue };
                let Some(id) = item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING).ok().and_then(take_string) else { continue };
                if name.is_empty() || is_noise(&name, &id) {
                    continue;
                }
                let target = windows::core::Interface::cast::<IShellItem2>(&item)
                    .ok()
                    .and_then(|i2| i2.GetString(&PKEY_LINK_TARGET).ok())
                    .and_then(take_string)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                out.push(App { name, id, target });
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        out.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
        out
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn list() -> Vec<App> {
        Vec::new()
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_and_noise() {
        assert_eq!(initials("Visual Studio Code"), "vsc");
        assert_eq!(initials("7-Zip File Manager"), "7zfm");
        assert!(is_noise("Uninstall Foo", "x"));
        assert!(is_noise("Foo Website", r"C:\x\foo.url"));
        assert!(!is_noise("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
    }

    #[test]
    fn window_match_prefers_app_ids() {
        let exe = PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe");
        let m = WindowMatch::new("Chrome", Some(exe.clone()), false);
        assert!(m.matches(Some("chrome"), None));
        // Another app sharing the program (an installed web app) isn't this one.
        assert!(!m.matches(Some("Chrome._crx_abc"), Some(&exe)));
        // No app ID: the program decides, compared case-insensitively.
        assert!(m.matches(None, Some(Path::new(r"c:\program files\google\chrome\application\CHROME.EXE"))));
        assert!(!m.matches(None, Some(Path::new(r"C:\Windows\notepad.exe"))));
        assert!(!m.matches(None, None));
    }

    #[test]
    fn window_match_ignores_unreliable_programs() {
        // Run with arguments, or a host for other things: only an app ID can match.
        let m = WindowMatch::new("x", Some(PathBuf::from(r"C:\Tools\app.exe")), true);
        assert!(!m.matches(None, Some(Path::new(r"C:\Tools\app.exe"))));
        let cmd = PathBuf::from(r"C:\Windows\System32\cmd.exe");
        assert!(!WindowMatch::new("x", Some(cmd.clone()), false).matches(None, Some(&cmd)));
        let doc = PathBuf::from(r"C:\Docs\readme.html");
        assert!(!WindowMatch::new("x", Some(doc.clone()), false).matches(None, Some(&doc)));
        assert!(WindowMatch::new("x", None, false).matches(Some("X"), None));
    }

    #[cfg(windows)]
    #[test]
    fn lists_start_menu_apps() {
        let apps = list();
        assert!(!apps.is_empty(), "every Windows install has some apps");
        assert!(apps.iter().all(|a| !a.name.is_empty() && !a.id.is_empty()));
    }
}
