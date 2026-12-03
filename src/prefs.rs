//! Persistent preferences shared by every window (`%APPDATA%\Folio\settings.json`).

use std::collections::{HashMap, HashSet};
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

/// A named, ordered group of folders shown in the sidebar. `id` is stable across renames.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub folders: Vec<PathBuf>,
    /// A name from [`WORKSPACE_COLORS`] (unknown names show no colour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// A name from [`WORKSPACE_ICONS`] (unknown names show the default icon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl Workspace {
    pub fn new(id: u64, name: impl Into<String>, folders: Vec<PathBuf>) -> Self {
        Workspace { id, name: name.into(), folders, ..Default::default() }
    }

    /// The colour as 0xRRGGBB, if one is set.
    pub fn rgb(&self) -> Option<u32> {
        let c = self.color.as_deref()?;
        WORKSPACE_COLORS.iter().find(|(name, _)| name.eq_ignore_ascii_case(c)).map(|(_, rgb)| *rgb)
    }

    /// The icon asset path.
    pub fn icon_path(&self) -> &'static str {
        self.icon
            .as_deref()
            .and_then(|i| WORKSPACE_ICONS.iter().find(|(name, _, _)| name.eq_ignore_ascii_case(i)))
            .map_or("icons/layers.svg", |(_, path, _)| path)
    }
}

/// Colours a workspace can have: (stored name, 0xRRGGBB). Readable on light and dark.
pub const WORKSPACE_COLORS: [(&str, u32); 8] = [
    ("Blue", 0x3b82f6),
    ("Teal", 0x14b8a6),
    ("Green", 0x22c55e),
    ("Yellow", 0xeab308),
    ("Orange", 0xf97316),
    ("Red", 0xef4444),
    ("Pink", 0xec4899),
    ("Purple", 0xa855f7),
];

/// Icons a workspace can have: (stored name, asset, label).
pub const WORKSPACE_ICONS: [(&str, &str, &str); 12] = [
    ("layers", "icons/layers.svg", "Layers"),
    ("briefcase", "icons/briefcase.svg", "Briefcase"),
    ("code", "icons/code.svg", "Code"),
    ("book", "icons/book-open.svg", "Book"),
    ("house", "icons/house.svg", "House"),
    ("star", "icons/star.svg", "Star"),
    ("heart", "icons/heart.svg", "Heart"),
    ("image", "icons/image.svg", "Picture"),
    ("music", "icons/music.svg", "Music"),
    ("game", "icons/gamepad-2.svg", "Game"),
    ("rocket", "icons/rocket.svg", "Rocket"),
    ("school", "icons/graduation-cap.svg", "School"),
];

/// Longest workspace name (characters).
pub const MAX_WORKSPACE_NAME: usize = 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Old (pre-workspace) pinned folders. Read for migration into "General", never written.
    #[serde(skip_serializing)]
    pub pins: Option<Vec<PathBuf>>,
    /// Never empty after [`Prefs::migrate`].
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The workspace new windows (and the restored session) start with.
    pub active_workspace: u64,
    /// The well-known folders were moved out of "General" into Quick access (done once).
    /// Missing in older files means "not yet" (not the default of a fresh install).
    #[serde(default)]
    pub quick_access_split: bool,
    /// Sidebar sections expanded (collapsed ones show only their heading).
    pub sidebar_quick_open: bool,
    pub sidebar_drives_open: bool,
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
    /// File extensions left out of the search index (lower-case, no dot, e.g. "pek").
    pub index_exclude_exts: Vec<String>,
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
            pins: None,
            // The well-known folders are in Quick access, so a new General starts empty.
            workspaces: vec![Workspace::new(1, "General", Vec::new())],
            active_workspace: 1,
            quick_access_split: true,
            sidebar_quick_open: true,
            sidebar_drives_open: true,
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
            index_exclude_exts: Vec::new(),
            launch_counts: HashMap::new(),
            launches: HashMap::new(),
            picks: Vec::new(),
            recent_launches: Vec::new(),
        }
    }
}

impl gpui_kit::Global for Prefs {}

/// Splits typed extensions ("pek, .CFA; *.tmp") into normalized ones ("pek", "cfa", "tmp").
pub fn parse_extensions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let e = part.trim().trim_start_matches('*').trim_start_matches('.').trim_end_matches('.').to_lowercase();
        if e.is_empty() || e.chars().any(|c| matches!(c, '\\' |'/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) {
            continue;
        }
        if !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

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
        // Pinned folders (before workspaces) become the "General" workspace, in order.
        if self.workspaces.is_empty() {
            let folders = self.pins.take().unwrap_or_default();
            self.workspaces.push(Workspace::new(1, "General", folders));
        }
        self.pins = None;
        // Desktop, Downloads, … now live in Quick access: take them out of "General" once.
        if !self.quick_access_split {
            self.split_quick_access(fs::quick_access_folders());
        }
        self.repair_workspaces();
    }

    /// Keeps workspaces usable whatever the file said: unique non-zero IDs, non-empty unique
    /// names, no duplicate folders within one, and an active workspace that exists.
    pub fn repair_workspaces(&mut self) {
        if self.workspaces.is_empty() {
            self.workspaces.push(Workspace::new(1, "General", Vec::new()));
        }
        let mut ids = HashSet::new();
        let mut next = self.workspaces.iter().map(|w| w.id).max().unwrap_or(0) + 1;
        let mut names: Vec<String> = Vec::new();
        for w in &mut self.workspaces {
            if w.id == 0 || !ids.insert(w.id) {
                w.id = next;
                ids.insert(next);
                next += 1;
            }
            let mut name: String = w.name.trim().chars().take(MAX_WORKSPACE_NAME).collect();
            if name.is_empty() {
                name = "Workspace".into();
            }
            let base = name.clone();
            let mut n = 2;
            while names.iter().any(|x| x.to_lowercase() == name.to_lowercase()) {
                name = format!("{base} ({n})");
                n += 1;
            }
            names.push(name.clone());
            w.name = name;
            let mut kept: Vec<PathBuf> = Vec::new();
            for f in w.folders.drain(..) {
                if !f.as_os_str().is_empty() && !kept.iter().any(|k| fs::same_path_lexical(k, &f)) {
                    kept.push(f);
                }
            }
            w.folders = kept;
        }
        if self.workspace(self.active_workspace).is_none() {
            self.active_workspace = self.workspaces[0].id;
        }
    }

    /// Removes the Quick access folders from the "General" workspace (other workspaces and
    /// other folders are left alone).
    pub fn split_quick_access(&mut self, quick: &[PathBuf]) {
        for w in &mut self.workspaces {
            if w.name.eq_ignore_ascii_case("General") {
                w.folders.retain(|f| !quick.iter().any(|q| fs::same_path_lexical(q, f)));
            }
        }
        self.quick_access_split = true;
    }

    pub fn workspace(&self, id: u64) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    fn workspace_mut(&mut self, id: u64) -> Option<&mut Workspace> {
        self.workspaces.iter_mut().find(|w| w.id == id)
    }

    /// `id` if it still exists, otherwise the first workspace.
    pub fn resolve_workspace(&self, id: u64) -> u64 {
        if self.workspace(id).is_some() { id } else { self.workspaces.first().map_or(0, |w| w.id) }
    }

    /// Checks a proposed workspace name (`except`: the workspace being renamed).
    pub fn validate_workspace_name(&self, name: &str, except: Option<u64>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type a name.".into());
        }
        if name.chars().count() > MAX_WORKSPACE_NAME {
            return Err(format!("Use at most {MAX_WORKSPACE_NAME} characters."));
        }
        if self.workspaces.iter().any(|w| Some(w.id) != except && w.name.to_lowercase() == name.to_lowercase()) {
            return Err(format!("There's already a workspace named “{name}”."));
        }
        Ok(name.to_string())
    }

    /// Creates a workspace (name already validated) and returns its ID.
    pub fn create_workspace(&mut self, name: &str, folders: Vec<PathBuf>) -> u64 {
        let id = self.workspaces.iter().map(|w| w.id).max().unwrap_or(0) + 1;
        self.workspaces.push(Workspace::new(id, name.trim(), Vec::new()));
        for f in folders {
            self.add_to_workspace(id, &f);
        }
        id
    }

    pub fn rename_workspace(&mut self, id: u64, name: &str) -> bool {
        let Ok(name) = self.validate_workspace_name(name, Some(id)) else { return false };
        match self.workspace_mut(id) {
            Some(w) => {
                w.name = name;
                true
            }
            None => false,
        }
    }

    /// Deletes a workspace unless it's the last one.
    pub fn delete_workspace(&mut self, id: u64) -> bool {
        if self.workspaces.len() <= 1 || self.workspace(id).is_none() {
            return false;
        }
        self.workspaces.retain(|w| w.id != id);
        self.active_workspace = self.resolve_workspace(self.active_workspace);
        true
    }

    /// Sets (or clears, with `None`) a workspace's colour / icon.
    pub fn set_workspace_look(&mut self, id: u64, color: Option<Option<String>>, icon: Option<Option<String>>) -> bool {
        let Some(w) = self.workspace_mut(id) else { return false };
        if let Some(c) = color {
            w.color = c;
        }
        if let Some(i) = icon {
            w.icon = i;
        }
        true
    }

    pub fn move_workspace(&mut self, from: usize, to: usize) -> bool {
        let n = self.workspaces.len();
        if from >= n || to >= n || from == to {
            return false;
        }
        let w = self.workspaces.remove(from);
        self.workspaces.insert(to, w);
        true
    }

    pub fn in_workspace(&self, id: u64, p: &Path) -> bool {
        self.workspace(id).is_some_and(|w| w.folders.iter().any(|x| fs::same_path_lexical(x, p)))
    }

    /// Adds a folder at the end (no-op if it's already there). Paths aren't probed.
    pub fn add_to_workspace(&mut self, id: u64, p: &Path) -> bool {
        if p.as_os_str().is_empty() || self.in_workspace(id, p) {
            return false;
        }
        match self.workspace_mut(id) {
            Some(w) => {
                w.folders.push(p.to_path_buf());
                true
            }
            None => false,
        }
    }

    pub fn remove_from_workspace(&mut self, id: u64, p: &Path) -> bool {
        let Some(w) = self.workspace_mut(id) else { return false };
        let before = w.folders.len();
        w.folders.retain(|x| !fs::same_path_lexical(x, p));
        w.folders.len() != before
    }

    pub fn move_in_workspace(&mut self, id: u64, from: usize, to: usize) -> bool {
        let Some(w) = self.workspace_mut(id) else { return false };
        let n = w.folders.len();
        if from >= n || to >= n || from == to {
            return false;
        }
        let f = w.folders.remove(from);
        w.folders.insert(to, f);
        true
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
    fn parses_typed_extensions() {
        assert_eq!(parse_extensions("pek, .CFA; *.tmp  tar.gz pek"), ["pek", "cfa", "tmp", "tar.gz"]);
        assert!(parse_extensions(" , . *.* a\\b").is_empty());
    }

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
    fn pins_migrate_into_general_once() {
        let mut p: Prefs = serde_json::from_str(r#"{"pins":["C:\\A","\\\\nas\\gone","c:\\a\\"]}"#).unwrap();
        p.migrate(0);
        assert_eq!(p.workspaces.len(), 1);
        let w = &p.workspaces[0];
        assert_eq!(w.name, "General");
        // Order kept, the unreachable share kept (never probed), lexical duplicate dropped.
        assert_eq!(w.folders, vec![PathBuf::from(r"C:\A"), PathBuf::from(r"\\nas\gone")]);
        assert_eq!(p.active_workspace, w.id);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("\"pins\""));
        // Migrating again (next start) changes nothing.
        let mut again: Prefs = serde_json::from_str(&json).unwrap();
        again.migrate(0);
        assert_eq!(again.workspaces, p.workspaces);
        // Empty old pins stay empty.
        let mut empty: Prefs = serde_json::from_str(r#"{"pins":[]}"#).unwrap();
        empty.migrate(0);
        assert!(empty.workspaces[0].folders.is_empty());
    }

    #[test]
    fn workspaces_are_repaired_and_edited() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"workspaces":[{"id":3,"name":" Work "},{"id":3,"name":"work","folders":["D:\\x","D:\\X\\"]},{"id":0,"name":""}],"active_workspace":99}"#,
        )
        .unwrap();
        p.migrate(0);
        let ids: HashSet<u64> = p.workspaces.iter().map(|w| w.id).collect();
        assert_eq!(ids.len(), 3, "IDs made unique");
        assert_eq!(p.workspaces.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), ["Work", "work (2)", "Workspace"]);
        assert_eq!(p.workspaces[1].folders.len(), 1);
        assert_eq!(p.active_workspace, p.workspaces[0].id, "unknown active falls back to the first");

        assert!(p.validate_workspace_name("WORK", None).is_err());
        assert!(p.validate_workspace_name("  ", None).is_err());
        assert_eq!(p.validate_workspace_name(" Work ", Some(p.workspaces[0].id)).unwrap(), "Work");
        let id = p.create_workspace("Client", vec![PathBuf::from(r"E:\c")]);
        assert!(p.in_workspace(id, Path::new(r"e:\C\")));
        assert!(!p.add_to_workspace(id, Path::new(r"E:\c")), "no duplicates");
        assert!(p.add_to_workspace(id, Path::new(r"E:\d")));
        assert!(p.move_in_workspace(id, 1, 0));
        assert_eq!(p.workspace(id).unwrap().folders[0], PathBuf::from(r"E:\d"));
        assert!(p.remove_from_workspace(id, Path::new(r"e:\d")));
        assert!(p.rename_workspace(id, "Client B"));
        assert!(!p.rename_workspace(id, "work"));

        p.active_workspace = id;
        assert!(p.delete_workspace(id));
        assert_ne!(p.active_workspace, id, "deleting the active one moves to a survivor");
        while p.workspaces.len() > 1 {
            assert!(p.delete_workspace(p.workspaces[0].id));
        }
        assert!(!p.delete_workspace(p.workspaces[0].id), "the last workspace stays");
    }

    #[test]
    fn quick_access_folders_leave_general_once() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"workspaces":[{"id":1,"name":"General","folders":["C:\\Users\\me\\Downloads","D:\\Work"]},{"id":2,"name":"Other","folders":["C:\\Users\\me\\Downloads"]}]}"#,
        )
        .unwrap();
        assert!(!p.quick_access_split, "settings from before Quick access haven't been split yet");
        p.split_quick_access(&[PathBuf::from(r"c:\users\me\downloads\")]);
        assert_eq!(p.workspaces[0].folders, vec![PathBuf::from(r"D:\Work")]);
        assert_eq!(p.workspaces[1].folders.len(), 1, "other workspaces keep their folders");
        assert!(p.quick_access_split);
        let fresh = Prefs::default();
        assert!(fresh.quick_access_split && fresh.workspaces[0].folders.is_empty());
    }

    #[test]
    fn workspace_look_tolerates_unknown_names() {
        let p: Prefs = serde_json::from_str(r#"{"workspaces":[{"id":1,"name":"A","color":"Chartreuse","icon":"unicorn"},{"id":2,"name":"B","color":"teal","icon":"code"}]}"#).unwrap();
        assert_eq!(p.workspaces[0].rgb(), None);
        assert_eq!(p.workspaces[0].icon_path(), "icons/layers.svg");
        assert_eq!(p.workspaces[1].rgb(), Some(0x14b8a6));
        assert_eq!(p.workspaces[1].icon_path(), "icons/code.svg");
        let mut q = p.clone();
        assert!(q.set_workspace_look(1, Some(None), Some(Some("star".into()))));
        let json = serde_json::to_string(&q.workspaces[0]).unwrap();
        assert!(!json.contains("color"), "no colour isn't written");
        assert_eq!(q.workspaces[0].icon_path(), "icons/star.svg");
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
