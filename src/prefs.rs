//! Persistent preferences shared by every window (`%APPDATA%\Folio\settings.json`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs::{self, Location, SortKey, Visibility};

/// How the file pane shows items. Ordered from most detailed / smallest to largest icons
/// (Ctrl+wheel steps through this order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewMode {
    #[default]
    Details,
    List,
    SmallIcons,
    MediumIcons,
    LargeIcons,
}

impl ViewMode {
    pub const ALL: [ViewMode; 5] = [ViewMode::Details, ViewMode::List, ViewMode::SmallIcons, ViewMode::MediumIcons, ViewMode::LargeIcons];

    pub fn label(self) -> &'static str {
        match self {
            ViewMode::Details => "Details",
            ViewMode::List => "List",
            ViewMode::SmallIcons => "Small icons",
            ViewMode::MediumIcons => "Medium icons",
            ViewMode::LargeIcons => "Large icons",
        }
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            ViewMode::LargeIcons => "Ctrl+Shift+2",
            ViewMode::MediumIcons => "Ctrl+Shift+3",
            ViewMode::SmallIcons => "Ctrl+Shift+4",
            ViewMode::List => "Ctrl+Shift+5",
            ViewMode::Details => "Ctrl+Shift+6",
        }
    }

    /// One step larger (`up`) or smaller, stopping at the ends.
    pub fn step(self, up: bool) -> ViewMode {
        let i = Self::ALL.iter().position(|v| *v == self).unwrap_or(0) as isize;
        let j = (i + if up { 1 } else { -1 }).clamp(0, Self::ALL.len() as isize - 1);
        Self::ALL[j as usize]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

/// Where Ctrl+T / + opens a new tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NewTabTarget {
    #[default]
    CurrentFolder,
    Home,
    ThisPc,
    Folder(PathBuf),
}

/// View and sort remembered for one folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderView {
    pub view: ViewMode,
    pub sort: SortKey,
    pub ascending: bool,
    /// Last use (a counter), for evicting the least recently used entries.
    #[serde(default)]
    pub used: u64,
}

/// Most folders whose view is remembered (least recently used are forgotten first).
pub const MAX_FOLDER_VIEWS: usize = 500;

/// A tab saved for the next start. Unknown kinds in a newer file are skipped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SessionTab {
    Dir { path: PathBuf },
    ThisPc,
    Server { name: String },
    Search { root: PathBuf, query: String },
    RecycleBin,
    Settings,
}

impl SessionTab {
    pub fn from_location(l: &Location) -> Self {
        match l {
            Location::ThisPc => SessionTab::ThisPc,
            Location::Dir(p) => SessionTab::Dir { path: p.clone() },
            Location::Server(s) => SessionTab::Server { name: s.clone() },
            Location::Search { root, query } => SessionTab::Search { root: root.clone(), query: query.clone() },
            Location::RecycleBin => SessionTab::RecycleBin,
            Location::Settings => SessionTab::Settings,
        }
    }

    pub fn location(&self) -> Location {
        match self {
            SessionTab::Dir { path } => Location::Dir(path.clone()),
            SessionTab::ThisPc => Location::ThisPc,
            SessionTab::Server { name } => Location::Server(name.clone()),
            SessionTab::Search { root, query } => Location::Search { root: root.clone(), query: query.clone() },
            SessionTab::RecycleBin => Location::RecycleBin,
            SessionTab::Settings => Location::Settings,
        }
    }
}

/// Something opened from the search palette (shown when the palette opens empty).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentLaunch {
    pub key: String,
    pub name: String,
    pub path: Option<PathBuf>,
    /// Set for apps (`shell:AppsFolder` parsing name).
    pub app_id: Option<String>,
    pub is_dir: bool,
}

/// Recent palette launches kept.
pub const MAX_RECENT_LAUNCHES: usize = 20;

/// How often and when something was opened from the palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchStat {
    pub count: u32,
    /// Seconds since 1970.
    pub last: u64,
}

/// Something opened from the palette for a query (normalized: lower case, single spaces).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub query: String,
    pub key: String,
    pub count: u32,
    pub last: u64,
}

const MAX_LAUNCHES: usize = 2000;
const MAX_PICKS: usize = 400;

/// Window position in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

fn dark() -> ThemePref {
    // Settings saved before the theme option existed were always dark: keep that look.
    ThemePref::Dark
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Startup {
    Home,
    ThisPc,
    LastLocation,
    Folder(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub pins: Vec<PathBuf>,
    pub startup: Startup,
    pub last_location: Option<PathBuf>,
    pub sort: SortKey,
    pub ascending: bool,
    pub show_hidden: bool,
    pub show_protected: bool,
    pub sidebar_width: f32,
    /// Width of the Details view's Name column.
    pub col_name: f32,
    pub col_date: f32,
    pub col_type: f32,
    pub col_size: f32,
    pub col_folder: f32,
    /// Restore the last window's tabs on startup.
    pub restore_tabs: bool,
    /// Old (v1) session format: folder paths only. Read for migration, never written.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub session_tabs: Vec<PathBuf>,
    pub session: Vec<SessionTab>,
    pub session_active: usize,
    /// Default view for folders without a remembered one.
    pub default_view: ViewMode,
    /// Per-folder view and sort (key: normalized lower-case path).
    pub folder_views: HashMap<String, FolderView>,
    pub folder_view_clock: u64,
    /// False = "Always show icons, never thumbnails".
    pub show_thumbnails: bool,
    /// Display file name extensions (display only; real names are always used).
    pub show_extensions: bool,
    pub show_checkboxes: bool,
    pub show_col_date: bool,
    pub show_col_type: bool,
    pub show_col_size: bool,
    pub preview_pane: bool,
    pub details_pane: bool,
    pub pane_width: f32,
    /// Expand the sidebar tree to the current folder.
    pub tree_follow: bool,
    /// Show the Network section ("Open a server…") in the sidebar.
    pub show_network: bool,
    /// Show the command bar (New, Cut, Copy, … Sort, View) above the file list.
    pub show_command_bar: bool,
    pub new_tab: NewTabTarget,
    #[serde(default = "dark")]
    pub theme: ThemePref,
    pub window: Option<WindowPlacement>,
    /// Peek's playback volume, 0–100.
    pub peek_volume: u8,
    /// Peek starts audio and video on its own.
    pub peek_autoplay: bool,
    /// Peek's media starts with repeat on.
    pub peek_repeat: bool,
    /// Peek's media starts muted.
    pub peek_muted: bool,
    /// Seconds before Peek's playback bar hides (0 = never).
    pub peek_bar_seconds: u8,
    /// Keep a Peek size dragged by the user across restarts.
    pub peek_remember_size: bool,
    /// The remembered Peek size (logical pixels).
    pub peek_size: Option<(f32, f32)>,
    /// Peek opens full screen.
    pub peek_fullscreen: bool,
    /// Keep running in the notification area when the last window closes (needed for the
    /// search shortcut).
    pub run_in_background: bool,
    /// Start (in the background) when signing in to Windows.
    pub start_with_windows: bool,
    /// The global search shortcut, e.g. "Alt+Space".
    pub hotkey: String,
    /// Drives / folders the search index covers (`None` = every fixed drive).
    pub index_drives: Option<Vec<PathBuf>>,
    /// Folders left out of the search index (besides the built-in system ones).
    pub index_excludes: Vec<PathBuf>,
    /// Old (lifetime counts without dates). Read for migration, never written.
    #[serde(skip_serializing)]
    pub launch_counts: HashMap<String, u32>,
    /// How often and when each search result was opened (key: lower-case path or app ID).
    pub launches: HashMap<String, LaunchStat>,
    /// Which result was opened for which query (most influential for ranking).
    pub picks: Vec<Pick>,
    /// Most recent first.
    pub recent_launches: Vec<RecentLaunch>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            pins: fs::default_pins(),
            startup: Startup::Home,
            last_location: None,
            sort: SortKey::Name,
            ascending: true,
            show_hidden: false,
            show_protected: false,
            sidebar_width: 220.,
            peek_volume: 100,
            peek_autoplay: true,
            peek_repeat: false,
            peek_muted: false,
            peek_bar_seconds: 3,
            peek_remember_size: false,
            peek_size: None,
            peek_fullscreen: false,
            col_name: 420.,
            col_date: 170.,
            col_type: 140.,
            col_size: 110.,
            col_folder: 260.,
            restore_tabs: true,
            session_tabs: Vec::new(),
            session: Vec::new(),
            session_active: 0,
            default_view: ViewMode::Details,
            folder_views: HashMap::new(),
            folder_view_clock: 0,
            show_thumbnails: true,
            show_extensions: true,
            show_checkboxes: false,
            show_col_date: true,
            show_col_type: true,
            show_col_size: true,
            preview_pane: false,
            details_pane: false,
            pane_width: 320.,
            tree_follow: false,
            show_network: true,
            show_command_bar: true,
            new_tab: NewTabTarget::CurrentFolder,
            theme: ThemePref::System,
            window: None,
            run_in_background: true,
            start_with_windows: false,
            hotkey: crate::hotkey::DEFAULT.to_string(),
            index_drives: None,
            index_excludes: Vec::new(),
            launch_counts: HashMap::new(),
            launches: HashMap::new(),
            picks: Vec::new(),
            recent_launches: Vec::new(),
        }
    }
}

impl gpui_kit::Global for Prefs {}

impl Prefs {
    pub fn path() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("FOLIO_CONFIG_DIR") {
            return Some(PathBuf::from(dir).join("settings.json"));
        }
        dirs::config_dir().map(|d| d.join("Folio").join("settings.json"))
    }

    pub fn load() -> Self {
        let mut p: Self = Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        p.migrate(crate::search::now_secs());
        p
    }

    /// Brings older settings up to date.
    pub fn migrate(&mut self, now: u64) {
        // Launch counts without dates count from now.
        for (key, count) in self.launch_counts.drain() {
            self.launches.entry(key).or_insert(LaunchStat { count, last: now });
        }
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            // Write then rename so a crash never leaves a half-written file.
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    /// Tabs to restore at startup, if enabled. Paths aren't probed here (a disconnected
    /// share would block startup); a tab that can't load shows its own recovery options.
    pub fn session(&self) -> Option<(Vec<fs::Location>, usize)> {
        if !self.restore_tabs {
            return None;
        }
        let tabs: Vec<fs::Location> = if !self.session.is_empty() {
            self.session.iter().map(SessionTab::location).collect()
        } else {
            self.session_tabs.iter().cloned().map(fs::Location::Dir).collect()
        };
        (!tabs.is_empty()).then(|| (tabs.clone(), self.session_active.min(tabs.len() - 1)))
    }

    /// Records the tabs of the window being closed (replaces the old format).
    pub fn set_session(&mut self, tabs: &[Location], active: usize) {
        self.session = tabs.iter().map(SessionTab::from_location).collect();
        self.session_tabs.clear();
        self.session_active = active.min(self.session.len().saturating_sub(1));
    }

    pub fn folder_key(p: &Path) -> String {
        let s = fs::normalize(p).to_string_lossy().replace('/', "\\");
        let s = s.trim_end_matches('\\');
        if s.is_empty() { "\\".into() } else { s.to_lowercase() }
    }

    fn view_key(l: &Location) -> Option<String> {
        match l {
            Location::Dir(p) => Some(Self::folder_key(p)),
            Location::ThisPc => Some("::thispc".into()),
            Location::Server(s) => Some(format!("::server:{}", s.to_lowercase())),
            Location::Search { .. } => Some("::search".into()),
            Location::RecycleBin => Some("::recyclebin".into()),
            Location::Settings => None,
        }
    }

    /// The view and sort for a location (remembered, or the defaults).
    pub fn view_for(&self, l: &Location) -> FolderView {
        Self::view_key(l)
            .and_then(|k| self.folder_views.get(&k).copied())
            .unwrap_or(FolderView { view: self.default_view, sort: self.sort, ascending: self.ascending, used: 0 })
    }

    /// Remembers the view and sort for a location, forgetting the least recently used
    /// folders beyond [`MAX_FOLDER_VIEWS`].
    pub fn remember_view(&mut self, l: &Location, view: ViewMode, sort: SortKey, ascending: bool) {
        let Some(key) = Self::view_key(l) else { return };
        self.folder_view_clock += 1;
        self.folder_views.insert(key, FolderView { view, sort, ascending, used: self.folder_view_clock });
        while self.folder_views.len() > MAX_FOLDER_VIEWS {
            let Some(oldest) = self.folder_views.iter().min_by_key(|(_, v)| v.used).map(|(k, _)| k.clone()) else { break };
            self.folder_views.remove(&oldest);
        }
    }

    /// Counts a palette launch (for `query`), and moves it to the front of the recent list.
    pub fn record_launch(&mut self, launch: RecentLaunch, query: &str, now: u64) {
        let stat = self.launches.entry(launch.key.clone()).or_default();
        stat.count += 1;
        stat.last = now;
        // Keep the map bounded: forget the least used (recent use counts more).
        if self.launches.len() > MAX_LAUNCHES {
            let weight = |l: &LaunchStat| l.count as f64 * 0.5f64.powf(now.saturating_sub(l.last) as f64 / (30.0 * 86_400.0));
            let mut v: Vec<(String, LaunchStat)> = self.launches.drain().collect();
            v.sort_by(|a, b| weight(&b.1).total_cmp(&weight(&a.1)));
            v.truncate(MAX_LAUNCHES * 3 / 4);
            self.launches = v.into_iter().collect();
        }
        let q = crate::search::pick_query(query);
        if !q.is_empty() {
            match self.picks.iter_mut().find(|p| p.query == q && p.key == launch.key) {
                Some(p) => {
                    p.count += 1;
                    p.last = now;
                }
                None => self.picks.push(Pick { query: q, key: launch.key.clone(), count: 1, last: now }),
            }
            if self.picks.len() > MAX_PICKS {
                self.picks.sort_by(|a, b| b.last.cmp(&a.last));
                self.picks.truncate(MAX_PICKS * 3 / 4);
            }
        }
        self.recent_launches.retain(|r| r.key != launch.key);
        self.recent_launches.insert(0, launch);
        self.recent_launches.truncate(MAX_RECENT_LAUNCHES);
    }

    pub fn visibility(&self) -> Visibility {
        Visibility { hidden: self.show_hidden, protected: self.show_protected }
    }

    pub fn is_pinned(&self, p: &std::path::Path) -> bool {
        self.pins.iter().any(|x| fs::same_path(x, p))
    }

    pub fn startup_location(&self) -> fs::Location {
        let home = || dirs::home_dir().map(fs::Location::Dir).unwrap_or(fs::Location::ThisPc);
        match &self.startup {
            Startup::Home => home(),
            Startup::ThisPc => fs::Location::ThisPc,
            // Network paths aren't probed (a dead share would block startup); the tab shows
            // recovery options if it can't load.
            Startup::LastLocation => match &self.last_location {
                Some(p) if fs::unc_server(p).is_some() || p.is_dir() => fs::Location::Dir(p.clone()),
                _ => home(),
            },
            Startup::Folder(p) if fs::unc_server(p).is_some() || p.is_dir() => fs::Location::Dir(p.clone()),
            Startup::Folder(_) => home(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_tolerates_missing_fields() {
        let p: Prefs = serde_json::from_str(r#"{"show_hidden": true}"#).unwrap();
        assert!(p.show_hidden);
        assert_eq!(p.sidebar_width, 220.);
        let mut q = Prefs::default();
        q.startup = Startup::Folder(PathBuf::from(r"C:\x"));
        q.sort = SortKey::Size;
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
        assert_eq!(back, q);
    }

    /// Settings written before views / sessions / themes existed keep their meaning.
    #[test]
    fn migrates_v1_settings() {
        let old = r#"{"pins":[],"startup":"Home","last_location":null,"sort":"Size","ascending":false,
            "show_hidden":true,"show_protected":false,"sidebar_width":250.0,"col_date":170.0,"col_type":140.0,
            "col_size":110.0,"col_folder":260.0,"restore_tabs":true,"session_tabs":["C:\\A","\\\\nas\\gone"],
            "session_active":1}"#;
        let p: Prefs = serde_json::from_str(old).unwrap();
        assert_eq!(p.theme, ThemePref::Dark, "old settings were always dark");
        assert_eq!(Prefs::default().theme, ThemePref::System);
        assert!(p.show_extensions && p.show_thumbnails && !p.show_checkboxes);
        // Old global sort becomes the default for every folder.
        let v = p.view_for(&Location::Dir(PathBuf::from(r"D:\Any")));
        assert_eq!((v.view, v.sort, v.ascending), (ViewMode::Details, SortKey::Size, false));
        // The old session is restored without probing paths (the UNC one stays, active index kept).
        let (tabs, active) = p.session().unwrap();
        assert_eq!(tabs, vec![Location::Dir(PathBuf::from(r"C:\A")), Location::Dir(PathBuf::from(r"\\nas\gone"))]);
        assert_eq!(active, 1);
        // Saving writes only the new format.
        let mut q = p.clone();
        q.set_session(&[Location::ThisPc], 0);
        let json = serde_json::to_string(&q).unwrap();
        assert!(!json.contains("session_tabs"));
        let back: Prefs = serde_json::from_str(&json).unwrap();
        assert_eq!(back.session().unwrap().0, vec![Location::ThisPc], "a This PC-only session doesn't revive stale folders");
    }

    #[test]
    fn migrates_launch_counts_and_records_picks() {
        let mut p: Prefs = serde_json::from_str(r#"{"launch_counts":{"app:calc":3}}"#).unwrap();
        p.migrate(1000);
        assert_eq!(p.launches["app:calc"], LaunchStat { count: 3, last: 1000 });
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("launch_counts"));
        let launch = RecentLaunch { key: "app:calc".into(), name: "Calculator".into(), path: None, app_id: Some("calc".into()), is_dir: false };
        p.record_launch(launch.clone(), "  Calc ", 2000);
        p.record_launch(launch, "calc", 3000);
        assert_eq!(p.launches["app:calc"], LaunchStat { count: 5, last: 3000 });
        assert_eq!(p.picks, vec![Pick { query: "calc".into(), key: "app:calc".into(), count: 2, last: 3000 }]);
        assert_eq!(p.recent_launches.len(), 1);
    }

    #[test]
    fn folder_views_are_per_folder_and_bounded() {
        let mut p = Prefs::default();
        let a = Location::Dir(PathBuf::from(r"C:\A"));
        let b = Location::Dir(PathBuf::from(r"C:\B"));
        p.remember_view(&a, ViewMode::LargeIcons, SortKey::Modified, false);
        assert_eq!(p.view_for(&a).view, ViewMode::LargeIcons);
        assert_eq!(p.view_for(&Location::Dir(PathBuf::from(r"c:\a\"))).view, ViewMode::LargeIcons, "case / trailing slash insensitive");
        assert_eq!(p.view_for(&b).view, ViewMode::Details);
        for i in 0..(MAX_FOLDER_VIEWS + 20) {
            p.remember_view(&Location::Dir(PathBuf::from(format!(r"C:\F{i}"))), ViewMode::List, SortKey::Name, true);
        }
        assert_eq!(p.folder_views.len(), MAX_FOLDER_VIEWS);
        assert_eq!(p.view_for(&a).view, ViewMode::Details, "least recently used folder was forgotten");
        assert_eq!(ViewMode::Details.step(false), ViewMode::Details);
        assert_eq!(ViewMode::Details.step(true), ViewMode::List);
        assert_eq!(ViewMode::LargeIcons.step(true), ViewMode::LargeIcons);
        let unknown: Result<Prefs, _> = serde_json::from_str(r#"{"session":[{"kind":"Dir","path":"C:\\x"}],"default_view":"MediumIcons"}"#);
        assert_eq!(unknown.unwrap().default_view, ViewMode::MediumIcons);
    }
}
