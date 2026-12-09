//! Persistent preferences shared by every window (`%APPDATA%\Folio\settings.json`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs::{self, Location, SortKey, Visibility};
pub use crate::web::WebProvider;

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

/// Shared text size for the sidebar and file pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextSize {
    #[default]
    Small,
    Medium,
    Large,
}

impl TextSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Large => "Large",
        }
    }

    pub fn rem_scale(self) -> f32 {
        match self {
            Self::Small => 0.75,
            Self::Medium => 0.875,
            Self::Large => 1.0,
        }
    }
}

/// The colour of toggles, focus lines, the Settings page marker and other highlights
/// (Windows 11's accent palette).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccentColor {
    #[default]
    Blue,
    Teal,
    Green,
    Purple,
    Pink,
    Red,
    Orange,
    Yellow,
    Graphite,
}

impl AccentColor {
    pub const ALL: [AccentColor; 9] = [
        AccentColor::Blue,
        AccentColor::Teal,
        AccentColor::Green,
        AccentColor::Purple,
        AccentColor::Pink,
        AccentColor::Red,
        AccentColor::Orange,
        AccentColor::Yellow,
        AccentColor::Graphite,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AccentColor::Blue => "Blue",
            AccentColor::Teal => "Teal",
            AccentColor::Green => "Green",
            AccentColor::Purple => "Purple",
            AccentColor::Pink => "Pink",
            AccentColor::Red => "Red",
            AccentColor::Orange => "Orange",
            AccentColor::Yellow => "Yellow",
            AccentColor::Graphite => "Graphite",
        }
    }

    /// RGB of the accent: a light shade on dark themes, a deep one on light themes (as Windows
    /// does, so text drawn on it stays readable: black on dark themes, white on light ones).
    pub fn rgb(self, dark: bool) -> u32 {
        let (on_dark, on_light) = match self {
            AccentColor::Blue => (0x4cc2ff, 0x0067c0),
            AccentColor::Teal => (0x3fd0c4, 0x00786f),
            AccentColor::Green => (0x6ccb5f, 0x107c10),
            AccentColor::Purple => (0xc19bff, 0x744da9),
            AccentColor::Pink => (0xff8fc8, 0xbf0077),
            AccentColor::Red => (0xff99a4, 0xc42b1c),
            AccentColor::Orange => (0xffb36b, 0xb5480b),
            AccentColor::Yellow => (0xffd34d, 0x8a5200),
            AccentColor::Graphite => (0xc5c5c5, 0x5d5a58),
        };
        if dark { on_dark } else { on_light }
    }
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
pub struct Collection {
    pub id: u64,
    pub name: String,
    /// The collection's items in order: folders and files (the name is from when it held only
    /// folders; [`Collection::files`] says which are files).
    #[serde(default)]
    pub folders: Vec<PathBuf>,
    /// The items of `folders` that are files (opened, not browsed). Recorded when added, so
    /// drawing and clicking never have to ask the disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PathBuf>,
    /// A name from [`COLLECTION_COLORS`] (unknown names show no colour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// A name from [`COLLECTION_ICONS`] (unknown names show the default icon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Shown only as its heading in the sidebar (every window).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    /// Left out of the sidebar entirely (shown again from Settings › Collections or Quickdraw).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

impl Collection {
    pub fn new(id: u64, name: impl Into<String>, folders: Vec<PathBuf>) -> Self {
        Collection { id, name: name.into(), folders, ..Default::default() }
    }

    /// Whether `p` is one of its items that is a file.
    pub fn is_file(&self, p: &Path) -> bool {
        self.files.iter().any(|f| fs::same_path_lexical(f, p))
    }

    /// Its folders (not files), in order.
    pub fn only_folders(&self) -> Vec<PathBuf> {
        self.folders.iter().filter(|f| !self.is_file(f)).cloned().collect()
    }

    /// The colour as 0xRRGGBB, if one is set.
    pub fn rgb(&self) -> Option<u32> {
        let c = self.color.as_deref()?;
        COLLECTION_COLORS.iter().find(|(name, _)| name.eq_ignore_ascii_case(c)).map(|(_, rgb)| *rgb)
    }

    /// The icon asset path.
    pub fn icon_path(&self) -> &'static str {
        self.icon
            .as_deref()
            .and_then(|i| COLLECTION_ICONS.iter().find(|(name, _, _)| name.eq_ignore_ascii_case(i)))
            .map_or("icons/layers.svg", |(_, path, _)| path)
    }
}

/// Colours a collection can have: (stored name, 0xRRGGBB). Readable on light and dark.
pub const COLLECTION_COLORS: [(&str, u32); 8] = [
    ("Blue", 0x3b82f6),
    ("Teal", 0x14b8a6),
    ("Green", 0x22c55e),
    ("Yellow", 0xeab308),
    ("Orange", 0xf97316),
    ("Red", 0xef4444),
    ("Pink", 0xec4899),
    ("Purple", 0xa855f7),
];

/// Icons a collection can have: (stored name, asset, label).
pub const COLLECTION_ICONS: [(&str, &str, &str); 36] = [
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
    ("folder", "icons/folder.svg", "Folder"),
    ("documents", "icons/file-text.svg", "Documents"),
    ("archive", "icons/archive.svg", "Archive"),
    ("bookmark", "icons/bookmark.svg", "Bookmark"),
    ("flag", "icons/flag.svg", "Flag"),
    ("calendar", "icons/calendar.svg", "Calendar"),
    ("people", "icons/users.svg", "People"),
    ("personal", "icons/user.svg", "Personal"),
    ("money", "icons/wallet.svg", "Money"),
    ("shopping", "icons/shopping-cart.svg", "Shopping"),
    ("camera", "icons/camera.svg", "Camera"),
    ("video", "icons/film.svg", "Video"),
    ("design", "icons/palette.svg", "Design"),
    ("terminal", "icons/terminal.svg", "Terminal"),
    ("database", "icons/database.svg", "Database"),
    ("cloud", "icons/cloud.svg", "Cloud"),
    ("web", "icons/globe.svg", "Web"),
    ("travel", "icons/plane.svg", "Travel"),
    ("ideas", "icons/lightbulb.svg", "Ideas"),
    ("science", "icons/flask-conical.svg", "Science"),
    ("tools", "icons/wrench.svg", "Tools"),
    ("package", "icons/package.svg", "Package"),
    ("nature", "icons/leaf.svg", "Nature"),
    ("trophy", "icons/trophy.svg", "Trophy"),
];

/// Longest collection name (characters).
pub const MAX_COLLECTION_NAME: usize = 60;

/// Reads a saved pane arrangement, or none when it can't be read (e.g. written by a newer
/// version), so an odd layout never costs the rest of the settings.
fn lenient_layout<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<crate::panes::SessionLayout>, D::Error> {
    let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
    Ok(serde_json::from_value(v).ok())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Old (pre-collection) pinned folders. Read for migration into "General", never written.
    #[serde(skip_serializing)]
    pub pins: Option<Vec<PathBuf>>,
    /// Never empty after [`Prefs::migrate`]. Each one is its own section of the sidebar, in
    /// this order. Also read as `workspaces` (the feature's name up to 0.1.4).
    #[serde(default, alias = "workspaces")]
    pub collections: Vec<Collection>,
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
    /// How `session`'s tabs were split into panes (none: one pane). Older versions ignore it
    /// and restore every tab in one pane.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_layout")]
    pub session_layout: Option<crate::panes::SessionLayout>,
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
    pub text_size: TextSize,
    /// Colour of toggles, focus lines and other highlights.
    pub accent: AccentColor,
    pub window: Option<WindowPlacement>,
    /// Peek's playback volume, 0–100.
    pub peek_volume: u8,
    /// Peek starts audio and video on its own.
    pub peek_autoplay: bool,
    /// Peek's media starts with repeat on.
    pub peek_repeat: bool,
    /// Peek's media starts muted.
    pub peek_muted: bool,
    /// Keep a Peek size dragged by the user across restarts.
    pub peek_remember_size: bool,
    /// Peek fades in each new item (images, text, documents; not video).
    pub peek_fade: bool,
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
    /// Folders, drives and Win+E open in Folio instead of File Explorer.
    pub default_file_manager: bool,
    /// In other apps' Open / Save dialogs, Ctrl+G shows the folder open in Folio and Quickdraw
    /// results go into the dialog.
    pub dialog_jump: bool,
    /// Drives / folders the search index covers (`None` = every fixed drive).
    pub index_drives: Option<Vec<PathBuf>>,
    /// Folders left out of the search index (besides the built-in system ones).
    pub index_excludes: Vec<PathBuf>,
    /// File extensions left out of the search index (lower-case, no dot, e.g. "pek").
    pub index_exclude_exts: Vec<String>,
    /// Folder names left out of the search index wherever they are (e.g. "node_modules").
    pub index_exclude_names: Vec<String>,
    /// Old (lifetime counts without dates). Read for migration, never written.
    #[serde(skip_serializing)]
    pub launch_counts: HashMap<String, u32>,
    /// How often and when each search result was opened (key: lower-case path or app ID).
    pub launches: HashMap<String, LaunchStat>,
    /// Which result was opened for which query (most influential for ranking).
    pub picks: Vec<Pick>,
    /// Most recent first.
    pub recent_launches: Vec<RecentLaunch>,
    /// Quickdraw's web searches, in the order Settings lists them. Missing in older files means
    /// none (the built-in ones are then added by [`Prefs::migrate`]).
    #[serde(default)]
    pub web_providers: Vec<WebProvider>,
    /// The built-in web searches were added (done once, so deleted ones stay deleted).
    /// Missing in older files means "not yet" (not the default of a fresh install).
    #[serde(default)]
    pub web_defaults_added: bool,
    /// Google was made the fallback search if none was chosen (done once, so turning it off sticks).
    #[serde(default)]
    pub web_fallback_defaulted: bool,
    /// Built-in web searches added with generic icons were given their site logos (done once).
    #[serde(default)]
    pub web_logos_added: bool,
    /// The provider offered with every search without a keyword (`None`: off). Missing in older
    /// files means off (then Google, once, by [`Prefs::migrate`]).
    #[serde(default)]
    pub web_fallback: Option<u64>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            pins: None,
            // The well-known folders are in Quick access, so a new General starts empty.
            collections: vec![Collection::new(1, "General", Vec::new())],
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
            peek_remember_size: false,
            peek_fade: true,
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
            session_layout: None,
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
            text_size: TextSize::default(),
            accent: AccentColor::Blue,
            window: None,
            run_in_background: true,
            start_with_windows: false,
            hotkey: crate::hotkey::DEFAULT.to_string(),
            default_file_manager: false,
            dialog_jump: true,
            index_drives: None,
            index_excludes: Vec::new(),
            index_exclude_exts: Vec::new(),
            index_exclude_names: Vec::new(),
            launch_counts: HashMap::new(),
            launches: HashMap::new(),
            picks: Vec::new(),
            recent_launches: Vec::new(),
            web_providers: crate::web::defaults(),
            web_defaults_added: true,
            web_fallback_defaulted: true,
            web_logos_added: true,
            // Google (the first built-in web search).
            web_fallback: Some(1),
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

/// The extensions (as stored: lower-case, no dot) matching a search, case-insensitively. A
/// query with a leading dot (".p") matches the start of the extension, otherwise any part.
pub fn filter_extensions<'a>(exts: &'a [String], query: &str) -> Vec<&'a String> {
    let q = query.trim().trim_start_matches('*').to_lowercase();
    let (q, prefix) = match q.strip_prefix('.') {
        Some(rest) => (rest.to_string(), true),
        None => (q, false),
    };
    exts.iter().filter(|e| if prefix { e.starts_with(&q) } else { e.contains(&q) }).collect()
}

/// The folder names matching a search: any part, case-insensitively.
pub fn filter_names<'a>(names: &'a [String], query: &str) -> Vec<&'a String> {
    let q = query.trim().to_lowercase();
    names.iter().filter(|n| n.to_lowercase().contains(&q)).collect()
}

/// Splits typed folder names ("node_modules, .git; Build Output") into trimmed, distinct ones
/// (case-insensitively); names with path or wildcard characters are dropped.
pub fn parse_folder_names(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split(|c: char| c == ',' || c == ';' || c == '\n') {
        let n = part.trim().trim_end_matches(|c| c == '\\' || c == '/').trim();
        if n.is_empty() || n == "." || n == ".." || n.chars().any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) {
            continue;
        }
        if !out.iter().any(|o| o.to_lowercase() == n.to_lowercase()) {
            out.push(n.to_string());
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
        // Pinned folders (before collections) become the "General" collection, in order.
        if self.collections.is_empty() {
            let folders = self.pins.take().unwrap_or_default();
            self.collections.push(Collection::new(1, "General", folders));
        }
        self.pins = None;
        // Desktop, Downloads, … now live in Quick access: take them out of "General" once.
        if !self.quick_access_split {
            self.split_quick_access(fs::quick_access_folders());
        }
        self.repair_collections();
        if !self.web_defaults_added {
            self.add_default_web_providers();
        }
        if !self.web_logos_added {
            crate::web::upgrade_default_icons(&mut self.web_providers);
            self.web_logos_added = true;
        }
        if !self.web_fallback_defaulted {
            if self.web_fallback.is_none() {
                self.web_fallback = self.web_providers.iter().find(|p| p.keyword.eq_ignore_ascii_case("google")).map(|p| p.id);
            }
            self.web_fallback_defaulted = true;
        }
        self.repair_web_providers();
    }

    /// Adds the built-in web searches after the user's own, skipping any whose keyword is
    /// already taken (done once).
    pub fn add_default_web_providers(&mut self) {
        let mut next = self.web_providers.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        for mut d in crate::web::defaults() {
            if self.web_providers.iter().any(|p| p.keyword.to_lowercase() == d.keyword) {
                continue;
            }
            d.id = next;
            next += 1;
            self.web_providers.push(d);
        }
        self.web_defaults_added = true;
    }

    /// Keeps web searches usable whatever the file said: unique non-zero IDs, trimmed fields,
    /// and a fallback that names an existing provider.
    pub fn repair_web_providers(&mut self) {
        let mut ids = HashSet::new();
        let mut next = self.web_providers.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        for p in &mut self.web_providers {
            if p.id == 0 || !ids.insert(p.id) {
                p.id = next;
                ids.insert(next);
                next += 1;
            }
            p.title = p.title.trim().to_string();
            p.keyword = p.keyword.trim().to_string();
            p.url = p.url.trim().to_string();
        }
        if self.web_fallback.is_some_and(|id| self.web_provider(id).is_none()) {
            self.web_fallback = None;
        }
    }

    pub fn web_provider(&self, id: u64) -> Option<&WebProvider> {
        self.web_providers.iter().find(|p| p.id == id)
    }

    /// The fallback provider, if one is chosen and enabled.
    pub fn web_fallback_provider(&self) -> Option<&WebProvider> {
        self.web_fallback.and_then(|id| self.web_provider(id)).filter(|p| p.enabled)
    }

    /// Checks a provider from the dialog (`except`: the one being edited).
    pub fn validate_web_provider(&self, draft: &WebProvider, except: Option<u64>) -> Result<WebProvider, String> {
        crate::web::validate(draft, &self.web_providers, except)
    }

    /// Adds (`id` 0 or unknown) or replaces a provider after validating it; returns its ID.
    pub fn save_web_provider(&mut self, draft: &WebProvider) -> Result<u64, String> {
        let existing = self.web_provider(draft.id).is_some().then_some(draft.id);
        let mut p = self.validate_web_provider(draft, existing)?;
        match existing.and_then(|id| self.web_providers.iter_mut().find(|x| x.id == id)) {
            Some(slot) => *slot = p,
            None => {
                p.id = self.web_providers.iter().map(|x| x.id).max().unwrap_or(0) + 1;
                self.web_providers.push(p);
            }
        }
        Ok(existing.unwrap_or_else(|| self.web_providers.last().map_or(0, |p| p.id)))
    }

    /// Deletes a provider (and stops using it as the fallback).
    pub fn delete_web_provider(&mut self, id: u64) -> bool {
        let before = self.web_providers.len();
        self.web_providers.retain(|p| p.id != id);
        if self.web_fallback == Some(id) {
            self.web_fallback = None;
        }
        self.web_providers.len() != before
    }

    pub fn set_web_provider_enabled(&mut self, id: u64, enabled: bool) -> bool {
        match self.web_providers.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.enabled = enabled;
                true
            }
            None => false,
        }
    }

    pub fn move_web_provider(&mut self, from: usize, to: usize) -> bool {
        let n = self.web_providers.len();
        if from >= n || to >= n || from == to {
            return false;
        }
        let p = self.web_providers.remove(from);
        self.web_providers.insert(to, p);
        true
    }

    /// Keeps collections usable whatever the file said: unique non-zero IDs, non-empty unique
    /// names and no duplicate folders within one.
    pub fn repair_collections(&mut self) {
        if self.collections.is_empty() {
            self.collections.push(Collection::new(1, "General", Vec::new()));
        }
        let mut ids = HashSet::new();
        let mut next = self.collections.iter().map(|w| w.id).max().unwrap_or(0) + 1;
        let mut names: Vec<String> = Vec::new();
        for w in &mut self.collections {
            if w.id == 0 || !ids.insert(w.id) {
                w.id = next;
                ids.insert(next);
                next += 1;
            }
            let mut name: String = w.name.trim().chars().take(MAX_COLLECTION_NAME).collect();
            if name.is_empty() {
                name = "Collection".into();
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
            let mut files: Vec<PathBuf> = Vec::new();
            for f in w.files.drain(..) {
                if w.folders.iter().any(|x| fs::same_path_lexical(x, &f)) && !files.iter().any(|k| fs::same_path_lexical(k, &f)) {
                    files.push(f);
                }
            }
            w.files = files;
        }
    }

    /// Removes the Quick access folders from the "General" collection (other collections and
    /// other folders are left alone).
    pub fn split_quick_access(&mut self, quick: &[PathBuf]) {
        for w in &mut self.collections {
            if w.name.eq_ignore_ascii_case("General") {
                w.folders.retain(|f| !quick.iter().any(|q| fs::same_path_lexical(q, f)));
            }
        }
        self.quick_access_split = true;
    }

    pub fn collection(&self, id: u64) -> Option<&Collection> {
        self.collections.iter().find(|w| w.id == id)
    }

    pub fn collection_mut(&mut self, id: u64) -> Option<&mut Collection> {
        self.collections.iter_mut().find(|w| w.id == id)
    }

    /// `id` if it still exists, otherwise the first collection.
    pub fn resolve_collection(&self, id: u64) -> u64 {
        if self.collection(id).is_some() { id } else { self.collections.first().map_or(0, |w| w.id) }
    }

    /// Checks a proposed collection name (`except`: the collection being renamed).
    pub fn validate_collection_name(&self, name: &str, except: Option<u64>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type a name.".into());
        }
        if name.chars().count() > MAX_COLLECTION_NAME {
            return Err(format!("Use at most {MAX_COLLECTION_NAME} characters."));
        }
        if self.collections.iter().any(|w| Some(w.id) != except && w.name.to_lowercase() == name.to_lowercase()) {
            return Err(format!("There's already a collection named “{name}”."));
        }
        Ok(name.to_string())
    }

    /// Creates a collection (name already validated) and returns its ID.
    pub fn create_collection(&mut self, name: &str, folders: Vec<PathBuf>) -> u64 {
        let id = self.collections.iter().map(|w| w.id).max().unwrap_or(0) + 1;
        self.collections.push(Collection::new(id, name.trim(), Vec::new()));
        for f in folders {
            self.add_to_collection(id, &f);
        }
        id
    }

    pub fn rename_collection(&mut self, id: u64, name: &str) -> bool {
        let Ok(name) = self.validate_collection_name(name, Some(id)) else { return false };
        match self.collection_mut(id) {
            Some(w) => {
                w.name = name;
                true
            }
            None => false,
        }
    }

    /// Deletes a collection unless it's the last one.
    pub fn delete_collection(&mut self, id: u64) -> bool {
        if self.collections.len() <= 1 || self.collection(id).is_none() {
            return false;
        }
        self.collections.retain(|w| w.id != id);
        true
    }

    /// Sets (or clears, with `None`) a collection's colour / icon.
    pub fn set_collection_look(&mut self, id: u64, color: Option<Option<String>>, icon: Option<Option<String>>) -> bool {
        let Some(w) = self.collection_mut(id) else { return false };
        if let Some(c) = color {
            w.color = c;
        }
        if let Some(i) = icon {
            w.icon = i;
        }
        true
    }

    pub fn move_collection(&mut self, from: usize, to: usize) -> bool {
        let n = self.collections.len();
        if from >= n || to >= n || from == to {
            return false;
        }
        let w = self.collections.remove(from);
        self.collections.insert(to, w);
        true
    }

    pub fn in_collection(&self, id: u64, p: &Path) -> bool {
        self.collection(id).is_some_and(|w| w.folders.iter().any(|x| fs::same_path_lexical(x, p)))
    }

    /// Adds a folder at the end (no-op if it's already there). Paths aren't probed.
    pub fn add_to_collection(&mut self, id: u64, p: &Path) -> bool {
        self.add_item(id, p, false)
    }

    /// Adds a folder or (`file`) a file at the end (no-op if it's already there).
    pub fn add_item(&mut self, id: u64, p: &Path, file: bool) -> bool {
        if p.as_os_str().is_empty() || self.in_collection(id, p) {
            return false;
        }
        match self.collection_mut(id) {
            Some(w) => {
                w.folders.push(p.to_path_buf());
                if file {
                    w.files.push(p.to_path_buf());
                }
                true
            }
            None => false,
        }
    }

    pub fn remove_from_collection(&mut self, id: u64, p: &Path) -> bool {
        let Some(w) = self.collection_mut(id) else { return false };
        let before = w.folders.len();
        w.folders.retain(|x| !fs::same_path_lexical(x, p));
        w.files.retain(|x| !fs::same_path_lexical(x, p));
        w.folders.len() != before
    }

    /// Moves (or with `copy`, copies) item `p` from collection `from` into collection `to`, at
    /// `at` (the end when `None`), keeping whether it's a file. An item already in `to` isn't
    /// added twice (a move still takes it out of `from`).
    pub fn transfer_item(&mut self, from: u64, to: u64, p: &Path, at: Option<usize>, copy: bool) -> bool {
        if from == to || self.collection(to).is_none() {
            return false;
        }
        let Some(src) = self.collection(from) else { return false };
        let Some(item) = src.folders.iter().find(|x| fs::same_path_lexical(x, p)).cloned() else { return false };
        let file = src.is_file(&item);
        let already = self.in_collection(to, &item);
        if !already {
            let Some(w) = self.collection_mut(to) else { return false };
            let at = at.unwrap_or(w.folders.len()).min(w.folders.len());
            w.folders.insert(at, item.clone());
            if file {
                w.files.push(item.clone());
            }
        }
        if !copy {
            self.remove_from_collection(from, &item);
        }
        !already || !copy
    }

    /// Whether any collection lists `from` or something inside it (lexically).
    pub fn collections_under(&self, from: &Path) -> bool {
        self.collections.iter().any(|w| w.folders.iter().any(|f| rebase(f, from, from).is_some()))
    }

    /// After `from` was renamed or moved to `to`, points every collection item at or inside
    /// `from` at its new path (lexically: the disk isn't asked). An item whose new path is
    /// already in that collection is dropped instead of listed twice. Returns how many changed.
    pub fn retarget_collections(&mut self, from: &Path, to: &Path) -> usize {
        let mut changed = 0;
        for w in &mut self.collections {
            let mut i = 0;
            while i < w.folders.len() {
                let Some(new) = rebase(&w.folders[i], from, to) else {
                    i += 1;
                    continue;
                };
                changed += 1;
                let old = w.folders[i].clone();
                let was_file = w.files.iter().any(|f| fs::same_path_lexical(f, &old));
                w.files.retain(|f| !fs::same_path_lexical(f, &old));
                if w.folders.iter().enumerate().any(|(j, x)| j != i && fs::same_path_lexical(x, &new)) {
                    w.folders.remove(i);
                    continue;
                }
                if was_file {
                    w.files.push(new.clone());
                }
                w.folders[i] = new;
                i += 1;
            }
        }
        changed
    }

    pub fn move_in_collection(&mut self, id: u64, from: usize, to: usize) -> bool {
        let Some(w) = self.collection_mut(id) else { return false };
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
        self.session_with_layout().map(|(tabs, active, _)| (tabs, active))
    }

    /// The session's tabs, active tab and pane arrangement (dropped when it was saved for a
    /// different set of tabs, e.g. by the old flat format).
    pub fn session_with_layout(&self) -> Option<(Vec<fs::Location>, usize, Option<crate::panes::SessionLayout>)> {
        if !self.restore_tabs {
            return None;
        }
        let tabs: Vec<fs::Location> = if !self.session.is_empty() {
            self.session.iter().map(SessionTab::location).collect()
        } else {
            self.session_tabs.iter().cloned().map(fs::Location::Dir).collect()
        };
        let layout = self.session_layout.clone().filter(|_| !self.session.is_empty());
        (!tabs.is_empty()).then(|| (tabs.clone(), self.session_active.min(tabs.len() - 1), layout))
    }

    /// Records the tabs of the window being closed (replaces the old format).
    pub fn set_session(&mut self, tabs: &[Location], active: usize) {
        self.set_session_layout(tabs, active, None);
    }

    /// Records the tabs (in pane order) and how they're split into panes.
    pub fn set_session_layout(&mut self, tabs: &[Location], active: usize, layout: Option<crate::panes::SessionLayout>) {
        self.session = tabs.iter().map(SessionTab::from_location).collect();
        self.session_tabs.clear();
        self.session_active = active.min(self.session.len().saturating_sub(1));
        self.session_layout = layout;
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
        match &self.startup {
            Startup::Home => fs::Location::home(),
            Startup::ThisPc => fs::Location::ThisPc,
            // Network paths aren't probed (a dead share would block startup); the tab shows
            // recovery options if it can't load.
            Startup::LastLocation => match &self.last_location {
                Some(p) if fs::unc_server(p).is_some() || p.is_dir() => fs::Location::Dir(p.clone()),
                _ => fs::Location::home(),
            },
            Startup::Folder(p) if fs::unc_server(p).is_some() || p.is_dir() => fs::Location::Dir(p.clone()),
            Startup::Folder(_) => fs::Location::home(),
        }
    }
}

/// `path` with its leading `from` replaced by `to`, if `path` is `from` or inside it
/// (component by component, ignoring case).
fn rebase(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    use std::path::Component;
    fn parts(p: &Path) -> Vec<Component<'_>> {
        p.components().filter(|c| !matches!(c, Component::CurDir)).collect()
    }
    let (p, f) = (parts(path), parts(from));
    if f.is_empty() || p.len() < f.len() {
        return None;
    }
    let same = p.iter().zip(&f).all(|(a, b)| a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase());
    if !same {
        return None;
    }
    let mut out = to.to_path_buf();
    for c in &p[f.len()..] {
        out.push(c.as_os_str());
    }
    Some(out)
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
    fn filters_extensions_by_search() {
        let exts: Vec<String> = ["pek", "cfa", "tmp", "tar.gz", "mp4"].iter().map(|s| s.to_string()).collect();
        assert_eq!(filter_extensions(&exts, ""), exts.iter().collect::<Vec<_>>());
        assert_eq!(filter_extensions(&exts, " P "), ["pek", "tmp", "mp4"]);
        assert_eq!(filter_extensions(&exts, ".p"), ["pek"]);
        assert_eq!(filter_extensions(&exts, "*.TAR"), ["tar.gz"]);
        assert_eq!(filter_extensions(&exts, ".gz"), Vec::<&String>::new());
    }

    #[test]
    fn filters_folder_names_by_search() {
        let names: Vec<String> = ["node_modules", ".git", "Build Output"].iter().map(|s| s.to_string()).collect();
        assert_eq!(filter_names(&names, " "), names.iter().collect::<Vec<_>>());
        assert_eq!(filter_names(&names, "OD"), ["node_modules"]);
        assert_eq!(filter_names(&names, "D O"), ["Build Output"]);
        assert_eq!(filter_names(&names, ".g"), [".git"]);
    }

    #[test]
    fn parses_typed_folder_names() {
        assert_eq!(parse_folder_names("node_modules, .git; Build Output\\ ;NODE_MODULES"), ["node_modules", ".git", "Build Output"]);
        assert!(parse_folder_names(" , . .. a\\b c/d *.tmp").is_empty());
    }

    #[test]
    fn round_trip_and_tolerates_missing_fields() {
        let p: Prefs = serde_json::from_str(r#"{"show_hidden": true}"#).unwrap();
        assert!(p.show_hidden);
        assert_eq!(p.sidebar_width, 220.);
        assert_eq!(p.text_size, TextSize::Small);
        let mut q = Prefs::default();
        q.startup = Startup::Folder(PathBuf::from(r"C:\x"));
        q.sort = SortKey::Size;
        q.text_size = TextSize::Large;
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
        assert_eq!(back, q);
    }

    #[test]
    fn web_providers_round_trip_and_are_edited() {
        use crate::web::ProviderIcon;
        let mut p = Prefs::default();
        p.web_providers.clear();
        p.web_fallback = None;
        let draft = |id: u64, keyword: &str| WebProvider {
            id,
            title: format!("T {keyword}"),
            keyword: keyword.into(),
            url: "https://example.com/s?q={q}".into(),
            ..Default::default()
        };
        let yt = p.save_web_provider(&draft(0, "yt")).unwrap();
        let wiki = p.save_web_provider(&WebProvider { icon: ProviderIcon::File(PathBuf::from(r"C:\i\w.png")), ..draft(0, "wiki") }).unwrap();
        assert_ne!(yt, wiki);
        assert!(p.save_web_provider(&draft(0, "YT")).is_err(), "keywords are unique");
        // Editing keeps the ID and position.
        assert_eq!(p.save_web_provider(&WebProvider { title: "YouTube".into(), ..draft(yt, "yt") }), Ok(yt));
        assert_eq!(p.web_providers[0].title, "YouTube");
        p.web_fallback = Some(wiki);
        assert!(p.set_web_provider_enabled(wiki, false));
        assert!(p.web_fallback_provider().is_none(), "a disabled fallback isn't offered");
        assert!(p.move_web_provider(1, 0));
        assert_eq!(p.web_providers[0].id, wiki);

        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);

        assert!(p.delete_web_provider(wiki));
        assert_eq!(p.web_fallback, None, "deleting the fallback turns it off");
        assert!(!p.delete_web_provider(wiki));
    }

    #[test]
    fn web_providers_are_repaired() {
        let json = r#"{"web_providers":[{"id":3,"title":" A ","keyword":" a ","url":"https://a/{q}"},
            {"id":3,"title":"B","keyword":"b"},{"title":"C"}],"web_fallback":42,"web_defaults_added":true}"#;
        let mut p: Prefs = serde_json::from_str(json).unwrap();
        p.migrate(0);
        let ids: Vec<u64> = p.web_providers.iter().map(|w| w.id).collect();
        assert_eq!(ids, [3, 4, 5]);
        assert_eq!((p.web_providers[0].title.as_str(), p.web_providers[0].keyword.as_str()), ("A", "a"));
        assert!(p.web_providers.iter().all(|w| w.enabled), "missing enabled means on");
        assert_eq!(p.web_fallback, None);
    }

    #[test]
    fn default_web_searches_are_added_once() {
        let keywords = |p: &Prefs| p.web_providers.iter().map(|w| w.keyword.clone()).collect::<Vec<_>>();
        // A fresh install has them, all valid.
        let fresh = Prefs::default();
        assert_eq!(keywords(&fresh), ["google", "ddg", "youtube", "github", "reddit"]);
        for w in &fresh.web_providers {
            assert!(crate::web::validate(w, &fresh.web_providers, Some(w.id)).is_ok(), "{}", w.title);
        }
        assert_eq!(fresh.web_fallback_provider().map(|w| w.keyword.as_str()), Some("google"), "Google is the fallback");
        // Older settings get them after their own, without taking a keyword already in use.
        let json = r#"{"web_providers":[{"id":7,"title":"My Tube","keyword":"YouTube","url":"https://y/{q}"}]}"#;
        let mut p: Prefs = serde_json::from_str(json).unwrap();
        p.migrate(0);
        assert_eq!(keywords(&p), ["YouTube", "google", "ddg", "github", "reddit"]);
        assert_eq!(p.web_providers.iter().map(|w| w.id).collect::<Vec<_>>(), [7, 8, 9, 10, 11]);
        assert_eq!(p.web_fallback, Some(8), "an unset fallback becomes Google once");
        // Deleted ones don't come back.
        p.delete_web_provider(8);
        let mut back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        back.migrate(0);
        assert!(!keywords(&back).contains(&"google".to_string()));
        assert_eq!(back.web_fallback, None, "a fallback turned off stays off");
        // A fallback the user already chose is kept.
        let json = r#"{"web_providers":[{"id":4,"title":"B","keyword":"b","url":"https://b/{q}"}],"web_fallback":4}"#;
        let mut p: Prefs = serde_json::from_str(json).unwrap();
        p.migrate(0);
        assert_eq!(p.web_fallback, Some(4));
    }

    /// The pane arrangement rides along the flat tab list: older settings (and older versions
    /// reading newer ones) see one pane with every tab; a layout that doesn't fit is dropped.
    #[test]
    fn session_layout_is_optional_and_backward_compatible() {
        use crate::panes::{Axis, SessionLayout, SessionNode};
        let old: Prefs = serde_json::from_str(r#"{"session":[{"kind":"Dir","path":"C:\\A"},{"kind":"ThisPc"}],"session_active":1}"#).unwrap();
        let (tabs, active, layout) = old.session_with_layout().unwrap();
        assert_eq!((tabs.len(), active, layout), (2, 1, None));
        let mut p = Prefs::default();
        let layout = SessionLayout {
            root: SessionNode::Split {
                axis: Axis::Row,
                ratio: 0.4,
                a: Box::new(SessionNode::Pane { tabs: 1, active: 0 }),
                b: Box::new(SessionNode::Pane { tabs: 2, active: 1 }),
            },
            focused: 1,
        };
        let three = [Location::ThisPc, Location::Dir(PathBuf::from(r"C:\A")), Location::RecycleBin];
        p.set_session_layout(&three, 2, Some(layout.clone()));
        let json = serde_json::to_string(&p).unwrap();
        let back: Prefs = serde_json::from_str(&json).unwrap();
        let (tabs, active, saved) = back.session_with_layout().unwrap();
        assert_eq!((tabs.len(), active), (3, 2));
        assert_eq!(saved, Some(layout.clone()));
        // The flat list alone (what older versions read) still has every tab.
        assert_eq!(back.session().unwrap().0.len(), 3);
        // Ids for the restored tabs: the layout applies only if it covers them exactly.
        assert!(crate::panes::Layout::from_session(&[1, 2, 3], &layout).is_some());
        assert!(crate::panes::Layout::from_session(&[1, 2], &layout).is_none());
        // One pane writes no layout at all.
        p.set_session(&three, 0);
        assert!(!serde_json::to_string(&p).unwrap().contains("session_layout"));
        // An unknown layout shape from a newer version doesn't cost the rest of the settings.
        let odd: Prefs = serde_json::from_str(r#"{"session_layout":{"root":{"kind":"Tabs"}},"default_view":"List"}"#).unwrap();
        assert_eq!((odd.session_layout, odd.default_view), (None, ViewMode::List));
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
        assert_eq!(p.collections.len(), 1);
        let w = &p.collections[0];
        assert_eq!(w.name, "General");
        // Order kept, the unreachable share kept (never probed), lexical duplicate dropped.
        assert_eq!(w.folders, vec![PathBuf::from(r"C:\A"), PathBuf::from(r"\\nas\gone")]);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("\"pins\""));
        // Migrating again (next start) changes nothing.
        let mut again: Prefs = serde_json::from_str(&json).unwrap();
        again.migrate(0);
        assert_eq!(again.collections, p.collections);
        // Empty old pins stay empty.
        let mut empty: Prefs = serde_json::from_str(r#"{"pins":[]}"#).unwrap();
        empty.migrate(0);
        assert!(empty.collections[0].folders.is_empty());
    }

    #[test]
    fn collections_are_repaired_and_edited() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"collections":[{"id":3,"name":" Work "},{"id":3,"name":"work","folders":["D:\\x","D:\\X\\"]},{"id":0,"name":""}]}"#,
        )
        .unwrap();
        p.migrate(0);
        let ids: HashSet<u64> = p.collections.iter().map(|w| w.id).collect();
        assert_eq!(ids.len(), 3, "IDs made unique");
        assert_eq!(p.collections.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), ["Work", "work (2)", "Collection"]);
        assert_eq!(p.collections[1].folders.len(), 1);

        assert!(p.validate_collection_name("WORK", None).is_err());
        assert!(p.validate_collection_name("  ", None).is_err());
        assert_eq!(p.validate_collection_name(" Work ", Some(p.collections[0].id)).unwrap(), "Work");
        let id = p.create_collection("Client", vec![PathBuf::from(r"E:\c")]);
        assert!(p.in_collection(id, Path::new(r"e:\C\")));
        assert!(!p.add_to_collection(id, Path::new(r"E:\c")), "no duplicates");
        assert!(p.add_to_collection(id, Path::new(r"E:\d")));
        assert!(p.move_in_collection(id, 1, 0));
        assert_eq!(p.collection(id).unwrap().folders[0], PathBuf::from(r"E:\d"));
        assert!(p.remove_from_collection(id, Path::new(r"e:\d")));
        assert!(p.rename_collection(id, "Client B"));
        assert!(!p.rename_collection(id, "work"));

        assert!(p.delete_collection(id));
        assert!(p.collection(id).is_none());
        while p.collections.len() > 1 {
            assert!(p.delete_collection(p.collections[0].id));
        }
        assert!(!p.delete_collection(p.collections[0].id), "the last collection stays");
    }

    #[test]
    fn quick_access_folders_leave_general_once() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"collections":[{"id":1,"name":"General","folders":["C:\\Users\\me\\Downloads","D:\\Work"]},{"id":2,"name":"Other","folders":["C:\\Users\\me\\Downloads"]}]}"#,
        )
        .unwrap();
        assert!(!p.quick_access_split, "settings from before Quick access haven't been split yet");
        p.split_quick_access(&[PathBuf::from(r"c:\users\me\downloads\")]);
        assert_eq!(p.collections[0].folders, vec![PathBuf::from(r"D:\Work")]);
        assert_eq!(p.collections[1].folders.len(), 1, "other collections keep their folders");
        assert!(p.quick_access_split);
        let fresh = Prefs::default();
        assert!(fresh.quick_access_split && fresh.collections[0].folders.is_empty());
    }

    #[test]
    fn files_are_marked_and_forgotten_with_their_item() {
        let mut p: Prefs = serde_json::from_str(r#"{"collections":[{"id":1,"name":"A","folders":["D:\\x"],"files":["D:\\gone.txt"]}]}"#).unwrap();
        p.migrate(0);
        assert!(p.collections[0].files.is_empty(), "a file marker without its item is dropped");
        assert!(p.add_item(1, Path::new(r"D:\notes.txt"), true));
        assert!(!p.add_item(1, Path::new(r"d:\NOTES.txt"), true), "no duplicates");
        let w = p.collection(1).unwrap();
        assert!(w.is_file(Path::new(r"d:\notes.txt")) && !w.is_file(Path::new(r"D:\x")));
        assert_eq!(w.only_folders(), vec![PathBuf::from(r"D:\x")]);
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(back.collections[0].is_file(Path::new(r"D:\notes.txt")));
        assert!(p.remove_from_collection(1, Path::new(r"D:\notes.txt")));
        assert!(p.collection(1).unwrap().files.is_empty());
        let plain = serde_json::to_string(&p.collections[0]).unwrap();
        assert!(!plain.contains("files"), "no files, no key");
    }

    #[test]
    fn renamed_and_moved_items_are_followed() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"collections":[{"id":1,"name":"A","folders":["D:\\Work\\src","D:\\Work\\notes.txt","D:\\Workshop","D:\\New\\src"],"files":["D:\\Work\\notes.txt"]},{"id":2,"name":"B","folders":["d:\\work"]}]}"#,
        )
        .unwrap();
        // The folder itself and everything inside it follow; a sibling with a longer name doesn't.
        assert_eq!(p.retarget_collections(Path::new(r"D:\Work"), Path::new(r"D:\Jobs")), 3);
        let a = &p.collections[0];
        assert_eq!(a.folders[0], PathBuf::from(r"D:\Jobs\src"));
        assert_eq!(a.folders[2], PathBuf::from(r"D:\Workshop"));
        assert!(a.is_file(Path::new(r"D:\Jobs\notes.txt")), "a file stays a file");
        assert_eq!(p.collections[1].folders, vec![PathBuf::from(r"D:\Jobs")]);
        // Moving onto something the collection already lists drops the duplicate.
        assert_eq!(p.retarget_collections(Path::new(r"D:\Jobs\src"), Path::new(r"D:\New\src")), 1);
        assert_eq!(p.collections[0].folders.iter().filter(|f| **f == PathBuf::from(r"D:\New\src")).count(), 1);
        assert_eq!(p.retarget_collections(Path::new(r"E:\other"), Path::new(r"E:\x")), 0);
    }

    #[test]
    fn items_move_and_copy_between_collections() {
        let mut p: Prefs = serde_json::from_str(
            r#"{"collections":[{"id":1,"name":"A","folders":["D:\\x","D:\\f.txt"],"files":["D:\\f.txt"]},{"id":2,"name":"B","folders":["D:\\y"]}]}"#,
        )
        .unwrap();
        assert!(p.transfer_item(1, 2, Path::new(r"D:\f.txt"), Some(0), true));
        assert_eq!(p.collection(2).unwrap().folders[0], PathBuf::from(r"D:\f.txt"));
        assert!(p.collection(2).unwrap().is_file(Path::new(r"D:\f.txt")), "kind kept");
        assert!(p.in_collection(1, Path::new(r"D:\f.txt")), "a copy stays in the source");
        assert!(!p.transfer_item(1, 2, Path::new(r"D:\f.txt"), None, true), "already there: nothing to copy");
        assert!(p.transfer_item(1, 2, Path::new(r"D:\f.txt"), None, false), "a move still removes it from the source");
        assert!(!p.in_collection(1, Path::new(r"D:\f.txt")));
        assert_eq!(p.collection(2).unwrap().folders.len(), 2);
        assert!(p.transfer_item(1, 2, Path::new(r"D:\x"), None, false));
        assert_eq!(p.collection(2).unwrap().folders.last().unwrap(), &PathBuf::from(r"D:\x"));
        assert!(!p.transfer_item(2, 2, Path::new(r"D:\x"), None, false), "same collection");
    }

    #[test]
    fn reads_settings_saved_as_workspaces() {
        let p: Prefs = serde_json::from_str(
            r#"{"workspaces":[{"id":1,"name":"A"},{"id":7,"name":"B","folders":["D:\\x"]}],"active_workspace":7}"#,
        )
        .unwrap();
        assert_eq!(p.collections.len(), 2);
        assert_eq!(p.collections[1].folders, vec![PathBuf::from(r"D:\x")]);
        assert!(!p.collections[1].collapsed && !p.collections[1].hidden, "old collections start expanded and shown");
    }

    #[test]
    fn collapsed_and_hidden_are_saved_only_when_set() {
        let mut p: Prefs = serde_json::from_str(r#"{"collections":[{"id":1,"name":"A"},{"id":2,"name":"B"}]}"#).unwrap();
        let plain = serde_json::to_string(&p.collections[0]).unwrap();
        assert!(!plain.contains("collapsed") && !plain.contains("hidden"));
        p.collection_mut(1).unwrap().collapsed = true;
        p.collection_mut(2).unwrap().hidden = true;
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(back.collections[0].collapsed && !back.collections[0].hidden);
        assert!(back.collections[1].hidden && !back.collections[1].collapsed);
    }

    #[test]
    fn collection_look_tolerates_unknown_names() {
        let p: Prefs = serde_json::from_str(r#"{"collections":[{"id":1,"name":"A","color":"Chartreuse","icon":"unicorn"},{"id":2,"name":"B","color":"teal","icon":"code"}]}"#).unwrap();
        assert_eq!(p.collections[0].rgb(), None);
        assert_eq!(p.collections[0].icon_path(), "icons/layers.svg");
        assert_eq!(p.collections[1].rgb(), Some(0x14b8a6));
        assert_eq!(p.collections[1].icon_path(), "icons/code.svg");
        let mut q = p.clone();
        assert!(q.set_collection_look(1, Some(None), Some(Some("star".into()))));
        let json = serde_json::to_string(&q.collections[0]).unwrap();
        assert!(!json.contains("color"), "no colour isn't written");
        assert_eq!(q.collections[0].icon_path(), "icons/star.svg");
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
