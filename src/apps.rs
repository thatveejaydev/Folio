//! Installed apps for the search palette: everything in the Start menu's "All apps" list
//! (desktop programs and Store apps), read from the shell's Applications folder
//! (`shell:AppsFolder`), the same source the Start menu uses.

use std::path::PathBuf;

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

    #[cfg(windows)]
    #[test]
    fn lists_start_menu_apps() {
        let apps = list();
        assert!(!apps.is_empty(), "every Windows install has some apps");
        assert!(apps.iter().all(|a| !a.name.is_empty() && !a.id.is_empty()));
    }
}
