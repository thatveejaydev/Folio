//! Filesystem helpers: locations, directory listing, sorting, name validation, path
//! resolution / completion, recursive search and display formatting.
//!
//! Everything here is plain Rust (Windows specifics live in `win.rs`) so it can be unit tested.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime};

// ---- locations -------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// The list of drives ("This PC").
    ThisPc,
    /// A folder on disk or a UNC share.
    Dir(PathBuf),
    /// Recursive name search under `root`.
    Search { root: PathBuf, query: String },
    /// The shares of a network server (`\\server`).
    Server(String),
    /// The current user's Recycle Bin (all fixed drives).
    RecycleBin,
    /// Application preferences.
    Settings,
}

impl Location {
    pub fn home() -> Self {
        // Resolve the Windows profile folder once, since sidebar renders also use it.
        static HOME: std::sync::OnceLock<Location> = std::sync::OnceLock::new();
        HOME.get_or_init(|| dirs::home_dir().map(Self::Dir).unwrap_or(Self::ThisPc)).clone()
    }

    pub fn title(&self) -> String {
        match self {
            Location::ThisPc => "This PC".into(),
            Location::Dir(p) => match p.file_name() {
                Some(n) => n.to_string_lossy().into_owned(),
                None => drive_label(p),
            },
            Location::Search { query, .. } => format!("Search: {query}"),
            Location::Server(s) => s.clone(),
            Location::RecycleBin => "Recycle Bin".into(),
            Location::Settings => "Settings".into(),
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::ThisPc => None,
            Location::Dir(p) => Some(match p.parent() {
                Some(parent) => Location::Dir(parent.to_path_buf()),
                None => match unc_server(p) {
                    Some(server) => Location::Server(server),
                    None => Location::ThisPc,
                },
            }),
            Location::Search { root, .. } => Some(Location::Dir(root.clone())),
            Location::Server(_) => Some(Location::ThisPc),
            Location::RecycleBin | Location::Settings => None,
        }
    }

    /// The folder that new items / pastes go into, if any.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Location::Dir(p) => Some(p),
            _ => None,
        }
    }

    /// Text shown when the address bar is edited.
    pub fn edit_text(&self) -> String {
        match self {
            Location::ThisPc => String::new(),
            Location::Dir(p) | Location::Search { root: p, .. } => p.to_string_lossy().into_owned(),
            Location::Server(s) => s.clone(),
            Location::RecycleBin => "Recycle Bin".into(),
            Location::Settings => String::new(),
        }
    }
}

/// "C:\" -> "C:"
pub fn drive_label(p: &Path) -> String {
    p.to_string_lossy().trim_end_matches(['\\', '/']).to_string()
}

/// `\\server\share\...` -> `\\server`
pub fn unc_server(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let rest = s.strip_prefix(r"\\")?;
    if rest.starts_with('?') || rest.starts_with('.') {
        return None;
    }
    let server = rest.split(['\\', '/']).next().filter(|s| !s.is_empty())?;
    Some(format!(r"\\{server}"))
}

/// Is this a bare `\\server` (no share)?
pub fn bare_server(text: &str) -> Option<String> {
    let t = text.trim_end_matches(['\\', '/']);
    let rest = t.strip_prefix(r"\\")?;
    (!rest.is_empty() && !rest.contains(['\\', '/']) && !rest.starts_with('?')).then(|| format!(r"\\{rest}"))
}

// ---- drives ------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    CdRom,
    RamDisk,
    Unknown,
}

impl DriveKind {
    pub fn describe(self) -> &'static str {
        match self {
            DriveKind::Fixed => "Local Disk",
            DriveKind::Removable => "Removable Disk",
            DriveKind::Network => "Network Drive",
            DriveKind::CdRom => "CD Drive",
            DriveKind::RamDisk => "RAM Disk",
            DriveKind::Unknown => "Drive",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveInfo {
    pub root: PathBuf,
    pub label: String,
    pub kind: DriveKind,
    pub total: Option<u64>,
    pub free: Option<u64>,
    /// `\\server\share` for mapped network drives.
    pub remote: Option<String>,
    /// False for disconnected network drives / empty card readers.
    pub connected: bool,
}

impl DriveInfo {
    pub fn display_name(&self) -> String {
        let letter = drive_label(&self.root);
        let name = if !self.label.is_empty() {
            self.label.clone()
        } else if let Some(remote) = &self.remote {
            remote.clone()
        } else {
            self.kind.describe().to_string()
        };
        format!("{name} ({letter})")
    }

    pub fn usage(&self) -> Option<f32> {
        match (self.total, self.free) {
            (Some(t), Some(f)) if t > 0 => Some(1.0 - f as f32 / t as f32),
            _ => None,
        }
    }

    pub fn status_text(&self) -> String {
        if !self.connected {
            return if self.kind == DriveKind::Network { "Disconnected".into() } else { "Not ready".into() };
        }
        match (self.free, self.total) {
            (Some(f), Some(t)) => format!("{} free of {}", format_size(f), format_size(t)),
            _ => String::new(),
        }
    }
}

// ---- entries -----------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub kind: String,
    pub hidden: bool,
    #[allow(dead_code)]
    pub system: bool,
    /// Raw Windows file attributes (0 for drives / shares).
    pub attrs: u32,
    /// For Recycle Bin items: where the item was deleted from (full original path).
    pub original: Option<PathBuf>,
    /// Containing folder, shown for search results.
    pub folder: Option<String>,
    /// Set for drives in "This PC".
    pub drive: Option<DriveInfo>,
}

impl Entry {
    /// Name as displayed: without the extension when extensions are hidden (files only,
    /// and never down to an empty name). The real name is used for everything else.
    pub fn display_name(&self, show_extensions: bool) -> &str {
        if show_extensions || self.is_dir || self.drive.is_some() {
            return &self.name;
        }
        match self.name.rfind('.') {
            Some(i) if i > 0 => &self.name[..i],
            _ => &self.name,
        }
    }

    /// Cloud placeholders / offline files: reading content would download or block.
    pub fn content_unavailable(&self) -> bool {
        content_unavailable(self.attrs)
    }

    pub fn is_real(&self) -> bool {
        self.drive.is_none() && self.kind != "Network share" && self.original.is_none()
    }

    pub fn modified_text(&self) -> String {
        if let Some(d) = &self.drive {
            // Drives have no date; show capacity there so it isn't clipped.
            return d.status_text();
        }
        self.modified.map(format_time).unwrap_or_default()
    }

    pub fn size_text(&self) -> String {
        if let Some(d) = &self.drive {
            return d.total.map(format_size).unwrap_or_default();
        }
        if self.is_dir { String::new() } else { format_size(self.size) }
    }
}

pub fn format_time(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t).format("%m/%d/%Y %I:%M %p").to_string()
}

/// "1.20 MB (1,258,291 bytes)", or just "29 bytes" when the exact count adds nothing.
pub fn size_with_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format_size(bytes);
    }
    let digits = bytes.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{} ({grouped} bytes)", format_size(bytes))
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.2} {}", UNITS[unit])
}

/// Type column text: the Windows description ("Text Document") when available, else a
/// quick fallback ("TXT File").
pub fn kind_for(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "File folder".into();
    }
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().into_owned());
    if let Some(desc) = crate::win::type_name(ext.as_deref().unwrap_or("")) {
        return desc;
    }
    match ext {
        Some(ext) => format!("{} File", ext.to_uppercase()),
        None => "File".into(),
    }
}

pub const ATTR_READONLY: u32 = 0x1;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_ARCHIVE: u32 = 0x20;
pub const ATTR_REPARSE: u32 = 0x400;
pub const ATTR_OFFLINE: u32 = 0x1000;
pub const ATTR_RECALL_ON_OPEN: u32 = 0x40000;
pub const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

pub fn content_unavailable(attrs: u32) -> bool {
    attrs & (ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(windows)]
pub fn attributes(md: &std::fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes()
}

#[cfg(not(windows))]
pub fn attributes(md: &std::fs::Metadata) -> u32 {
    if md.permissions().readonly() { ATTR_READONLY } else { 0 }
}

/// What the user chose to see.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Visibility {
    /// Items with the Hidden attribute.
    pub hidden: bool,
    /// "Protected operating system files": Hidden + System. Needs `hidden` too.
    pub protected: bool,
}

impl Visibility {
    pub fn allows(&self, attrs: u32) -> bool {
        let hidden = attrs & ATTR_HIDDEN != 0;
        let system = attrs & ATTR_SYSTEM != 0;
        if !hidden {
            return true;
        }
        if system { self.hidden && self.protected } else { self.hidden }
    }
}

pub fn entry_from(path: PathBuf, md: std::fs::Metadata) -> Entry {
    let attrs = attributes(&md);
    let mut md = md;
    // Follow symlinks / junctions so linked folders behave like folders.
    if md.file_type().is_symlink() {
        if let Ok(target) = std::fs::metadata(&path) {
            md = target;
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let is_dir = md.is_dir();
    Entry {
        kind: kind_for(&name, is_dir),
        name,
        is_dir,
        size: if is_dir { 0 } else { md.len() },
        modified: md.modified().ok(),
        hidden: attrs & ATTR_HIDDEN != 0,
        system: attrs & ATTR_SYSTEM != 0,
        attrs,
        original: None,
        folder: None,
        drive: None,
        path,
    }
}

pub fn drive_entries(drives: &[DriveInfo]) -> Vec<Entry> {
    drives
        .iter()
        .map(|d| Entry {
            name: d.display_name(),
            path: d.root.clone(),
            is_dir: true,
            size: d.total.unwrap_or(0),
            modified: None,
            kind: d.kind.describe().into(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: Some(d.clone()),
        })
        .collect()
}

pub fn share_entries(server: &str, shares: &[String]) -> Vec<Entry> {
    shares
        .iter()
        .map(|s| Entry {
            name: s.clone(),
            path: PathBuf::from(format!(r"{server}\{s}\")),
            is_dir: true,
            size: 0,
            modified: None,
            kind: "Network share".into(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: None,
        })
        .collect()
}

// ---- sorting -----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortKey {
    Name,
    Modified,
    Kind,
    Size,
    Folder,
}

pub fn sort<E: std::borrow::Borrow<Entry>>(entries: &mut [E], key: SortKey, ascending: bool) {
    entries.sort_by(|a, b| {
        let (a, b): (&Entry, &Entry) = (a.borrow(), b.borrow());
        // Folders always come first, like Explorer.
        let dirs = b.is_dir.cmp(&a.is_dir);
        if dirs != Ordering::Equal {
            return dirs;
        }
        let by_name = || natural_cmp(&a.name, &b.name);
        let ord = match key {
            SortKey::Name => by_name(),
            SortKey::Modified => a.modified.cmp(&b.modified).then_with(by_name),
            SortKey::Kind => a.kind.cmp(&b.kind).then_with(by_name),
            SortKey::Size => a.size.cmp(&b.size).then_with(by_name),
            SortKey::Folder => natural_cmp(a.folder.as_deref().unwrap_or(""), b.folder.as_deref().unwrap_or(""))
                .then_with(by_name),
        };
        if ascending { ord } else { ord.reverse() }
    });
}

/// Case-insensitive comparison that orders digit runs numerically ("file2" < "file10").
pub fn natural_cmp(mut a: &str, mut b: &str) -> Ordering {
    loop {
        match (a.as_bytes().first().copied(), b.as_bytes().first().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.bytes().take_while(u8::is_ascii_digit).count();
                let nb = b.bytes().take_while(u8::is_ascii_digit).count();
                let (da, rest_a) = a.split_at(na);
                let (db, rest_b) = b.split_at(nb);
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = rest_a;
                b = rest_b;
            }
            (Some(x), Some(y)) if x.is_ascii() && y.is_ascii() => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[1..];
                b = &b[1..];
            }
            _ => {
                let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) else { unreachable!() };
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[x.len_utf8()..];
                b = &b[y.len_utf8()..];
            }
        }
    }
}

// ---- names -------------------------------------------------------------------------

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Checks a single file/folder name against Windows rules.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("A name can't be empty.".into());
    }
    if let Some(c) = name.chars().find(|c| r#"\/:*?"<>|"#.contains(*c) || (*c as u32) < 32) {
        let shown = if (c as u32) < 32 { "control characters".to_string() } else { format!("\"{c}\"") };
        return Err(format!(
            "A name can't contain {shown}. These characters aren't allowed: \\ / : * ? \" < > |"
        ));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("A name can't end with a period or a space.".into());
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!("\"{stem}\" is a reserved device name in Windows."));
    }
    if name.encode_utf16().count() > 255 {
        return Err("The name is too long (255 characters max).".into());
    }
    Ok(())
}

fn split_name(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// "report.txt" -> "report (2).txt" (first free).
pub fn unique_name(dir: &Path, name: &str, is_dir: bool) -> String {
    let (stem, ext) = split_name(name, is_dir);
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| !dir.join(candidate).exists())
        .unwrap()
}

/// Name for copying an item into its own folder: "report - Copy.txt", "report - Copy (2).txt".
pub fn copy_name(dir: &Path, name: &str, is_dir: bool) -> String {
    let (stem, ext) = split_name(name, is_dir);
    let first = format!("{stem} - Copy{ext}");
    if !dir.join(&first).exists() {
        return first;
    }
    unique_name(dir, &first, is_dir)
}

/// First free "New folder", "New folder (2)", ...
pub fn new_folder_name(dir: &Path) -> String {
    if !dir.join("New folder").exists() { "New folder".into() } else { unique_name(dir, "New folder", true) }
}

/// Byte range of the part of a name to preselect when renaming (stem for files).
pub fn stem_range(name: &str, is_dir: bool) -> std::ops::Range<usize> {
    0..split_name(name, is_dir).0.len()
}

// ---- paths -------------------------------------------------------------------------

/// Expands Windows `%VAR%` references. Unknown variables are left untouched.
pub fn expand_env(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lexically resolves `.` and `..` (never above the root).
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Turns address-bar text into an absolute path: strips quotes, expands `%VAR%` and `~`,
/// resolves paths relative to `current`, and treats `C:` as `C:\`.
pub fn resolve_input(raw: &str, current: Option<&Path>) -> PathBuf {
    let text = expand_env(raw.trim().trim_matches('"'));
    let text = if text == "~" || text.starts_with("~\\") || text.starts_with("~/") {
        match dirs::home_dir() {
            Some(h) => format!("{}{}", h.display(), &text[1..]),
            None => text,
        }
    } else {
        text
    };
    let bytes = text.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return PathBuf::from(format!("{text}\\"));
    }
    let p = PathBuf::from(&text);
    let joined = if p.is_absolute() || text.starts_with(r"\\") {
        p
    } else if let Some(cur) = current {
        if text.starts_with('\\') || text.starts_with('/') {
            // "\Windows" means the root of the current drive.
            let root: PathBuf = cur.components().take(2).collect();
            root.join(text.trim_start_matches(['\\', '/']))
        } else {
            cur.join(p)
        }
    } else {
        p
    };
    if text.starts_with(r"\\") { joined } else { normalize(&joined) }
}

/// Address-bar completion: folders matching the last segment of `text`.
/// Returns full replacement texts (ending in `\`), keeping what the user typed before it.
pub fn completions(text: &str, current: Option<&Path>, limit: usize) -> Vec<String> {
    let text = text.trim_start_matches('"');
    let split = text.rfind(['\\', '/']).map(|i| i + 1);
    let (base_text, prefix) = match split {
        Some(i) => (text[..i].to_string(), &text[i..]),
        None if text.len() == 2 && text.ends_with(':') => (format!("{text}\\"), ""),
        None => (String::new(), text),
    };
    let dir = if base_text.is_empty() {
        match current {
            Some(c) => c.to_path_buf(),
            None => return Vec::new(),
        }
    } else {
        resolve_input(&base_text, current)
    };
    if bare_server(&base_text).is_some() {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let needle = prefix.to_lowercase();
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.to_lowercase().starts_with(&needle) {
                return None;
            }
            let Ok(ft) = e.file_type() else { return None };
            #[cfg(windows)]
            let is_dir = {
                use std::os::windows::fs::FileTypeExt;
                ft.is_dir() || ft.is_symlink_dir() || (ft.is_symlink() && e.path().is_dir())
            };
            #[cfg(not(windows))]
            let is_dir = ft.is_dir() || (ft.is_symlink() && e.path().is_dir());
            is_dir.then_some(name)
        })
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    names.truncate(limit);
    names.into_iter().map(|n| format!("{base_text}{n}\\")).collect()
}

fn path_key(p: &Path) -> String {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| normalize(p));
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or(s);
    let s = s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s);
    s.trim_end_matches('\\').to_lowercase()
}

/// True if `path` is `ancestor` or inside it (case-insensitive, resolves links when possible).
pub fn is_within(path: &Path, ancestor: &Path) -> bool {
    let (p, a) = (path_key(path), path_key(ancestor));
    p == a || p.starts_with(&format!("{a}\\"))
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// Case-insensitive comparison without touching the disk (no link resolution).
pub fn same_path_lexical(a: &Path, b: &Path) -> bool {
    let k = |p: &Path| normalize(p).to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    k(a) == k(b)
}

/// Root ("C:\" or "\\server\share") used to decide move-vs-copy on drag.
pub fn volume_root(p: &Path) -> String {
    match p.components().next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().to_lowercase(),
        _ => String::new(),
    }
}

// ---- search & sizes ----------------------------------------------------------------

/// Case-insensitive name match. Without wildcards it's a substring match; `*` and `?` are
/// wildcards over the whole name. Linear-time (no exponential backtracking).
pub fn name_matches(name: &str, query: &str) -> bool {
    let name = name.to_lowercase();
    let query = query.to_lowercase();
    if !query.contains(['*', '?']) {
        return name.contains(&query);
    }
    wildcard(&name.chars().collect::<Vec<_>>(), &query.chars().collect::<Vec<_>>())
}

/// Classic greedy wildcard matcher: O(n·m) worst case, no recursion.
fn wildcard(n: &[char], q: &[char]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while i < n.len() {
        if j < q.len() && (q[j] == '?' || q[j] == n[i]) {
            i += 1;
            j += 1;
        } else if j < q.len() && q[j] == '*' {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(s) = star {
            j = s + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < q.len() && q[j] == '*' {
        j += 1;
    }
    j == q.len()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmp {
    Gt,
    Lt,
    Eq,
}

/// A parsed search / filter query: name words plus optional `ext:`, `size:`, `modified:`
/// and `type:` terms, e.g. `report ext:pdf,docx size:>1mb modified:>2026-01-01 type:file`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    words: Vec<String>,
    exts: Vec<String>,
    size: Option<(Cmp, u64)>,
    modified: Option<(Cmp, SystemTime)>,
    kind: Option<bool>, // Some(true) = folders only
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let idx = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let n: f64 = num.parse().ok()?;
    let mul = match unit.trim() {
        "" | "b" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1024.0f64.powi(4),
        _ => return None,
    };
    Some((n * mul) as u64)
}

fn parse_date(s: &str) -> Option<SystemTime> {
    use chrono::{Datelike, Local, NaiveDate, TimeZone};
    let now = Local::now();
    let date = match s {
        "today" => now.date_naive(),
        "yesterday" => now.date_naive() - chrono::Duration::days(1),
        "week" => now.date_naive() - chrono::Duration::days(7),
        "month" => now.date_naive() - chrono::Duration::days(30),
        "year" => NaiveDate::from_ymd_opt(now.year(), 1, 1)?,
        other => NaiveDate::parse_from_str(other, "%Y-%m-%d").ok()?,
    };
    let dt = Local.from_local_datetime(&date.and_hms_opt(0, 0, 0)?).earliest()?;
    Some(SystemTime::from(dt))
}

fn split_cmp(v: &str) -> (Cmp, &str) {
    if let Some(r) = v.strip_prefix(">=").or_else(|| v.strip_prefix('>')) {
        (Cmp::Gt, r)
    } else if let Some(r) = v.strip_prefix("<=").or_else(|| v.strip_prefix('<')) {
        (Cmp::Lt, r)
    } else {
        (Cmp::Eq, v.strip_prefix('=').unwrap_or(v))
    }
}

impl Query {
    pub fn parse(text: &str) -> Self {
        let mut q = Query::default();
        for token in text.split_whitespace() {
            let lower = token.to_lowercase();
            if let Some(v) = lower.strip_prefix("ext:") {
                q.exts.extend(v.split(',').filter(|e| !e.is_empty()).map(|e| e.trim_start_matches('.').to_string()));
            } else if let Some(v) = lower.strip_prefix("size:") {
                let (c, rest) = split_cmp(v);
                match parse_size(rest) {
                    Some(n) => q.size = Some((if c == Cmp::Eq { Cmp::Gt } else { c }, n)),
                    None => q.words.push(lower),
                }
            } else if let Some(v) = lower.strip_prefix("modified:").or_else(|| lower.strip_prefix("date:")) {
                let (c, rest) = split_cmp(v);
                match parse_date(rest) {
                    // "modified:week" means "since a week ago".
                    Some(t) => q.modified = Some((if c == Cmp::Eq { Cmp::Gt } else { c }, t)),
                    None => q.words.push(lower),
                }
            } else if let Some(v) = lower.strip_prefix("type:").or_else(|| lower.strip_prefix("kind:")) {
                q.kind = match v {
                    "folder" | "folders" | "dir" => Some(true),
                    "file" | "files" => Some(false),
                    _ => None,
                };
            } else {
                q.words.push(lower);
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        *self == Query::default()
    }

    /// The name words (lower-case; may hold `*` / `?` wildcards).
    pub fn words(&self) -> &[String] {
        &self.words
    }

    /// `ext:` terms, lower-case without the dot.
    pub fn exts(&self) -> &[String] {
        &self.exts
    }

    /// `type:` — `Some(true)` for folders only, `Some(false)` for files only.
    pub fn kind(&self) -> Option<bool> {
        self.kind
    }

    pub fn has_size(&self) -> bool {
        self.size.is_some()
    }

    /// Whether a modified time passes the `modified:` term (true without one).
    pub fn modified_ok(&self, m: Option<SystemTime>) -> bool {
        match self.modified {
            None => true,
            Some((c, t)) => m.is_some_and(|m| match c {
                Cmp::Gt | Cmp::Eq => m >= t,
                Cmp::Lt => m < t,
            }),
        }
    }

    /// Whether a size passes the `size:` term (true without one).
    pub fn size_ok(&self, size: u64) -> bool {
        match self.size {
            None => true,
            Some((Cmp::Gt, n)) => size >= n,
            Some((Cmp::Lt, n)) => size <= n,
            Some((Cmp::Eq, n)) => size == n,
        }
    }

    pub fn matches_name(&self, name: &str) -> bool {
        self.words.iter().all(|w| name_matches(name, w))
            && (self.exts.is_empty()
                || Path::new(name)
                    .extension()
                    .is_some_and(|e| self.exts.iter().any(|x| e.to_string_lossy().eq_ignore_ascii_case(x))))
    }

    pub fn matches(&self, e: &Entry) -> bool {
        if !self.matches_name(&e.name) {
            return false;
        }
        if let Some(k) = self.kind {
            if e.is_dir != k {
                return false;
            }
        }
        if let Some((c, n)) = self.size {
            if e.is_dir {
                return false;
            }
            let ok = match c {
                Cmp::Gt => e.size >= n,
                Cmp::Lt => e.size <= n,
                Cmp::Eq => e.size == n,
            };
            if !ok {
                return false;
            }
        }
        if let Some((c, t)) = self.modified {
            let Some(m) = e.modified else { return false };
            let ok = match c {
                Cmp::Gt | Cmp::Eq => m >= t,
                Cmp::Lt => m < t,
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

/// Reports progress for slow folder scans and returns the full, sorted list.
/// Quick scans publish only the final list, so the UI never shows an unsorted intermediate list.
pub fn stream_dir(
    dir: &Path,
    vis: Visibility,
    sort_by: (SortKey, bool),
    cancel: &AtomicBool,
    mut sink: impl FnMut(Vec<Entry>),
) -> std::io::Result<(Vec<Entry>, bool)> {
    let rd = std::fs::read_dir(dir)?;
    let mut all = Vec::new();
    let mut sent = 0;
    let mut last_flush = Instant::now();
    let mut completed = true;
    for entry in rd {
        if cancel.load(AtomicOrdering::Relaxed) {
            completed = false;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(md) = entry.metadata() else { continue };
        if !vis.allows(attributes(&md)) {
            continue;
        }
        all.push(entry_from(entry.path(), md));
        if last_flush.elapsed() >= Duration::from_millis(200) {
            sink(all[sent..].to_vec());
            sent = all.len();
            last_flush = Instant::now();
        }
    }
    sort(&mut all, sort_by.0, sort_by.1);
    Ok((all, completed))
}

/// What a recursive search found.
#[derive(Debug, Default)]
pub struct SearchOutcome {
    pub entries: Vec<Entry>,
    /// False when stopped before every folder was read.
    pub completed: bool,
    /// Folders that couldn't be read (access denied, gone, offline): the results may be
    /// incomplete. At most [`MAX_SKIPPED`] are kept; `skipped_count` has the total.
    pub skipped: Vec<(PathBuf, String)>,
    pub skipped_count: usize,
}

pub const MAX_SKIPPED: usize = 200;

/// Recursively searches `root` for entries matching `query`, calling `sink` with batches and
/// returning everything found, sorted. Doesn't follow junctions/symlinks. Checks `cancel`
/// for every entry. Unreadable folders are reported, not silently skipped.
pub fn search(
    root: &Path,
    query: &str,
    vis: Visibility,
    sort_by: (SortKey, bool),
    cancel: &AtomicBool,
    mut sink: impl FnMut(Vec<Entry>, &Path, usize),
) -> SearchOutcome {
    let q = Query::parse(query);
    let mut skipped = Vec::new();
    let mut skipped_count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    let mut all = Vec::new();
    let mut batch = Vec::new();
    let mut last_flush = Instant::now();
    let mut completed = true;
    'outer: while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                skipped_count += 1;
                if skipped.len() < MAX_SKIPPED {
                    let why = match e.kind() {
                        std::io::ErrorKind::PermissionDenied => "Access denied".to_string(),
                        std::io::ErrorKind::NotFound => "No longer exists".to_string(),
                        _ => e.to_string().split(" (os error").next().unwrap_or_default().to_string(),
                    };
                    skipped.push((dir.clone(), why));
                }
                continue;
            }
        };
        for entry in rd.flatten() {
            if cancel.load(AtomicOrdering::Relaxed) {
                completed = false;
                break 'outer;
            }
            let Ok(md) = entry.metadata() else { continue };
            let attrs = attributes(&md);
            if !vis.allows(attrs) {
                continue;
            }
            let path = entry.path();
            if md.is_dir() && attrs & ATTR_REPARSE == 0 && !md.file_type().is_symlink() {
                stack.push(path.clone());
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if q.matches_name(&name) {
                let mut e = entry_from(path, md);
                if q.matches(&e) {
                    e.folder = Some(dir.to_string_lossy().into_owned());
                    batch.push(e.clone());
                    all.push(e);
                }
            }
            if batch.len() >= 200 || last_flush.elapsed().as_millis() > 150 {
                sink(std::mem::take(&mut batch), &dir, skipped_count);
                last_flush = Instant::now();
            }
        }
    }
    sink(batch, root, skipped_count);
    sort(&mut all, sort_by.0, sort_by.1);
    SearchOutcome { entries: all, completed, skipped, skipped_count }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirStats {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
}

/// Total size of a file or folder tree (doesn't follow junctions).
pub fn tree_stats(path: &Path, cancel: &AtomicBool) -> DirStats {
    tree_stats_progress(path, cancel, &mut |_| {})
}

/// [`tree_stats`] that reports running totals after each folder it reads.
pub fn tree_stats_progress(path: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(&DirStats)) -> DirStats {
    let mut stats = DirStats::default();
    if cancel.load(AtomicOrdering::Relaxed) {
        return stats;
    }
    let Ok(md) = std::fs::symlink_metadata(path) else {
        stats.skipped += 1;
        return stats;
    };
    if !md.is_dir() {
        stats.files = 1;
        stats.bytes = md.len();
        return stats;
    }
    if attributes(&md) & ATTR_REPARSE != 0 || content_unavailable(attributes(&md)) {
        stats.skipped += 1;
        return stats;
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(AtomicOrdering::Relaxed) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            stats.skipped += 1;
            continue;
        };
        for entry in rd {
            if cancel.load(AtomicOrdering::Relaxed) {
                return stats;
            }
            let Ok(entry) = entry else {
                stats.skipped += 1;
                continue;
            };
            let Ok(md) = entry.metadata() else {
                stats.skipped += 1;
                continue;
            };
            if md.is_dir() {
                stats.dirs += 1;
                let attrs = attributes(&md);
                if attrs & ATTR_REPARSE == 0 && !content_unavailable(attrs) && !md.file_type().is_symlink() {
                    stack.push(entry.path());
                } else {
                    stats.skipped += 1;
                }
            } else {
                stats.files += 1;
                stats.bytes += md.len();
            }
        }
        progress(&stats);
    }
    stats
}

/// Icon asset path (Lucide, bundled by gpui-kit) for a list entry.
pub fn icon_for(entry: &Entry) -> &'static str {
    if let Some(d) = &entry.drive {
        return match d.kind {
            DriveKind::Network => "icons/server.svg",
            DriveKind::Removable => "icons/usb.svg",
            DriveKind::CdRom => "icons/disc.svg",
            _ => "icons/hard-drive.svg",
        };
    }
    if entry.kind == "Network share" {
        return "icons/folder-symlink.svg";
    }
    if entry.is_dir {
        return "icons/folder.svg";
    }
    let ext = Path::new(&entry.name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tif" | "tiff" | "heic" => "icons/file-image.svg",
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "wma" => "icons/file-music.svg",
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" => "icons/file-video.svg",
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" => "icons/file-archive.svg",
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "cs" | "go" | "java" | "json" | "toml"
        | "yaml" | "yml" | "html" | "css" | "ps1" | "sh" | "bat" => "icons/file-code.svg",
        "txt" | "md" | "pdf" | "doc" | "docx" | "rtf" | "log" | "csv" => "icons/file-text.svg",
        _ => "icons/file.svg",
    }
}

static KNOWN_FOLDER_ICONS: std::sync::OnceLock<Vec<(PathBuf, &'static str)>> = std::sync::OnceLock::new();

/// Look up known folders and their icons once, without probing their contents.
fn known_folder_icons() -> &'static [(PathBuf, &'static str)] {
    KNOWN_FOLDER_ICONS.get_or_init(|| {
        [
            (dirs::desktop_dir(), "icons/monitor.svg"),
            (dirs::download_dir(), "icons/download.svg"),
            (dirs::document_dir(), "icons/file-text.svg"),
            (dirs::picture_dir(), "icons/image.svg"),
            (dirs::video_dir(), "icons/video.svg"),
            (dirs::audio_dir(), "icons/music.svg"),
        ]
        .into_iter()
        .filter_map(|(path, icon)| Some((path?, icon)))
        .collect()
    })
}

static QUICK_ACCESS_FOLDERS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

/// Resolve which Quick access folders exist. May probe storage on first use.
pub fn quick_access_folders() -> &'static [PathBuf] {
    QUICK_ACCESS_FOLDERS.get_or_init(|| known_folder_icons().iter().filter(|(p, _)| p.is_dir()).map(|(p, _)| p.clone()).collect())
}

pub fn cached_quick_access_folders() -> Option<&'static [PathBuf]> {
    QUICK_ACCESS_FOLDERS.get().map(Vec::as_slice)
}

/// Sidebar icon for a pinned folder. Compare paths without opening the folder.
pub fn pin_icon(p: &Path) -> &'static str {
    KNOWN_FOLDER_ICONS.get().into_iter().flatten()
        .find(|(folder, _)| same_path_lexical(folder, p))
        .map(|(_, icon)| *icon)
        .unwrap_or_else(|| if unc_server(p).is_some() { "icons/folder-symlink.svg" } else { "icons/folder.svg" })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A unique temp directory, removed on drop.
    pub struct TempDir(pub PathBuf);
    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "folio-test-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["file10", "File2", "file1", "a"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a", "file1", "File2", "file10"]);
        assert_eq!(natural_cmp("a01", "a1"), Ordering::Equal);
        assert_eq!(natural_cmp("café2", "CAFÉ10"), Ordering::Less);
        assert_eq!(natural_cmp("é", "E"), Ordering::Greater);
        assert_eq!(natural_cmp("é", "É"), Ordering::Equal);
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(10), "10 bytes");
        assert_eq!(format_size(1_268_777), "1.21 MB");
    }

    #[test]
    fn parents() {
        let root = Location::Dir(PathBuf::from("C:\\"));
        assert_eq!(root.parent(), Some(Location::ThisPc));
        assert_eq!(root.title(), "C:");
        let share = Location::Dir(PathBuf::from(r"\\nas\media\"));
        assert_eq!(share.parent(), Some(Location::Server(r"\\nas".into())));
        assert_eq!(Location::Server(r"\\nas".into()).parent(), Some(Location::ThisPc));
        assert_eq!(bare_server(r"\\nas\"), Some(r"\\nas".into()));
        assert_eq!(bare_server(r"\\nas\media"), None);
    }

    #[test]
    fn names() {
        assert!(validate_name("ok name.txt").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("what?").is_err());
        assert!(validate_name("trailing.").is_err());
        assert!(validate_name("trailing ").is_err());
        assert!(validate_name("CON").is_err());
        assert!(validate_name("nul.txt").is_err());
        assert!(validate_name("console").is_ok());
        assert!(validate_name(&"x".repeat(256)).is_err());
        assert_eq!(stem_range("photo.jpg", false), 0..5);
        assert_eq!(stem_range("folder.v2", true), 0..9);
        assert_eq!(stem_range(".gitignore", false), 0..10);
    }

    #[test]
    fn unique_and_copy_names() {
        let t = TempDir::new("names");
        std::fs::write(t.0.join("a.txt"), "").unwrap();
        std::fs::write(t.0.join("a (2).txt"), "").unwrap();
        assert_eq!(unique_name(&t.0, "a.txt", false), "a (3).txt");
        assert_eq!(copy_name(&t.0, "a.txt", false), "a - Copy.txt");
        std::fs::write(t.0.join("a - Copy.txt"), "").unwrap();
        assert_eq!(copy_name(&t.0, "a.txt", false), "a - Copy (2).txt");
        assert_eq!(new_folder_name(&t.0), "New folder");
        std::fs::create_dir(t.0.join("New folder")).unwrap();
        assert_eq!(new_folder_name(&t.0), "New folder (2)");
    }

    #[test]
    fn env_and_resolution() {
        // SAFETY: tests in this module don't read this variable concurrently.
        unsafe { std::env::set_var("FOLIO_TEST_VAR", r"C:\Data") };
        assert_eq!(expand_env(r"%FOLIO_TEST_VAR%\x"), r"C:\Data\x");
        assert_eq!(expand_env("100% sure"), "100% sure");
        assert_eq!(expand_env("%NOPE_NOT_SET_123%"), "%NOPE_NOT_SET_123%");
        let cur = Path::new(r"C:\Users\me\Docs");
        assert_eq!(resolve_input("..", Some(cur)), PathBuf::from(r"C:\Users\me"));
        assert_eq!(resolve_input(r"sub\.\deeper", Some(cur)), PathBuf::from(r"C:\Users\me\Docs\sub\deeper"));
        assert_eq!(resolve_input("d:", Some(cur)), PathBuf::from(r"d:\"));
        assert_eq!(resolve_input(r"\Windows", Some(cur)), PathBuf::from(r"C:\Windows"));
        assert_eq!(resolve_input(r#""%FOLIO_TEST_VAR%\..\x""#, None), PathBuf::from(r"C:\x"));
    }

    #[test]
    fn completion() {
        let t = TempDir::new("complete");
        std::fs::create_dir(t.0.join("Alpha")).unwrap();
        std::fs::create_dir(t.0.join("alps")).unwrap();
        std::fs::create_dir(t.0.join("Beta")).unwrap();
        std::fs::write(t.0.join("alpha.txt"), "").unwrap();
        let base = format!("{}\\", t.0.display());
        assert_eq!(
            completions(&format!("{base}al"), None, 10),
            vec![format!("{base}Alpha\\"), format!("{base}alps\\")]
        );
        assert_eq!(completions("b", Some(&t.0), 10), vec!["Beta\\".to_string()]);
    }

    #[test]
    fn within() {
        let t = TempDir::new("within");
        let inner = t.0.join("a").join("b");
        std::fs::create_dir_all(&inner).unwrap();
        assert!(is_within(&inner, &t.0.join("a")));
        assert!(is_within(&t.0.join("a"), &t.0.join("A")));
        assert!(!is_within(&t.0.join("ab"), &t.0.join("a")));
    }

    #[test]
    fn matching_and_search() {
        assert!(name_matches("Report Final.DOCX", "final"));
        assert!(name_matches("photo_001.jpg", "*.JPG"));
        assert!(name_matches("a1.txt", "a?.txt"));
        assert!(!name_matches("a12.txt", "a?.txt"));
        let t = TempDir::new("search");
        std::fs::create_dir_all(t.0.join("x").join("y")).unwrap();
        std::fs::write(t.0.join("x").join("y").join("needle.txt"), "").unwrap();
        std::fs::write(t.0.join("needle2.md"), "").unwrap();
        std::fs::write(t.0.join("other.md"), "").unwrap();
        let mut streamed = Vec::new();
        let out = search(&t.0, "needle", Visibility::default(), (SortKey::Name, true), &AtomicBool::new(false), |b, _, _| streamed.extend(b));
        let (found, done) = (out.entries, out.completed);
        assert!(done);
        assert_eq!(out.skipped_count, 0);
        assert_eq!(streamed.len(), found.len());
        let mut names: Vec<_> = found.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["needle.txt", "needle2.md"]);
        assert!(found.iter().all(|e| e.folder.is_some()));
        let out = search(&t.0, "needle", Visibility::default(), (SortKey::Name, true), &AtomicBool::new(true), |_, _, _| {});
        assert!(!out.completed);
        // A folder that can't be read is reported as skipped, not silently ignored.
        let out = search(&t.0.join("missing-root"), "x", Visibility::default(), (SortKey::Name, true), &AtomicBool::new(false), |_, _, _| {});
        assert_eq!(out.skipped_count, 1);
        assert_eq!(out.skipped[0].0, t.0.join("missing-root"));
    }

    #[test]
    fn display_names_hide_only_the_extension() {
        let mk = |name: &str, is_dir: bool| Entry {
            name: name.into(),
            path: PathBuf::from(name),
            is_dir,
            size: 0,
            modified: None,
            kind: String::new(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: None,
        };
        assert_eq!(mk("report.final.pdf", false).display_name(false), "report.final");
        assert_eq!(mk("report.final.pdf", false).display_name(true), "report.final.pdf");
        assert_eq!(mk(".gitignore", false).display_name(false), ".gitignore");
        assert_eq!(mk("folder.v2", true).display_name(false), "folder.v2");
        assert!(Query::parse("pdf").matches(&mk("report.final.pdf", false)), "search uses the real name");
    }

    #[test]
    fn wildcard_is_linear() {
        let name = "a".repeat(5000);
        let pattern = format!("{}b", "*a".repeat(40));
        let t = std::time::Instant::now();
        assert!(!name_matches(&name, &pattern));
        assert!(t.elapsed().as_millis() < 500);
        assert!(name_matches("abcabc.txt", "*bc*.t?t"));
    }

    #[test]
    fn query_terms() {
        let mk = |name: &str, is_dir: bool, size: u64| Entry {
            name: name.into(),
            path: PathBuf::from(name),
            is_dir,
            size,
            modified: Some(SystemTime::now()),
            kind: String::new(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: None,
        };
        let q = Query::parse("rep ext:pdf,DOCX size:>1kb");
        assert!(q.matches(&mk("Report.docx", false, 5000)));
        assert!(!q.matches(&mk("Report.docx", false, 10)));
        assert!(!q.matches(&mk("Report.txt", false, 5000)));
        assert!(Query::parse("type:folder").matches(&mk("x", true, 0)));
        assert!(!Query::parse("type:folder").matches(&mk("x", false, 0)));
        assert!(Query::parse("modified:today").matches(&mk("x", false, 0)));
        assert!(!Query::parse("modified:<2000-01-01").matches(&mk("x", false, 0)));
        assert!(Query::parse("").is_empty());
    }

    #[test]
    fn streaming_listing_sorts_and_cancels() {
        let t = TempDir::new("stream");
        for n in ["b.txt", "a.txt", "c.txt"] {
            std::fs::write(t.0.join(n), "").unwrap();
        }
        let mut streamed = 0;
        let started = Instant::now();
        let (all, done) = stream_dir(&t.0, Visibility::default(), (SortKey::Name, true), &AtomicBool::new(false), |b| streamed += b.len()).unwrap();
        assert!(done);
        if started.elapsed() < Duration::from_millis(200) {
            assert_eq!(streamed, 0);
        }
        assert_eq!(all.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a.txt", "b.txt", "c.txt"]);
        let (_, done) = stream_dir(&t.0, Visibility::default(), (SortKey::Name, true), &AtomicBool::new(true), |_| {}).unwrap();
        assert!(!done);
    }

    #[test]
    fn visibility_rules() {
        let none = Visibility::default();
        let hidden = Visibility { hidden: true, protected: false };
        let all = Visibility { hidden: true, protected: true };
        assert!(none.allows(0) && none.allows(ATTR_SYSTEM));
        assert!(!none.allows(ATTR_HIDDEN));
        assert!(hidden.allows(ATTR_HIDDEN));
        assert!(!hidden.allows(ATTR_HIDDEN | ATTR_SYSTEM));
        assert!(all.allows(ATTR_HIDDEN | ATTR_SYSTEM));
    }

    #[test]
    fn stats() {
        let t = TempDir::new("stats");
        std::fs::create_dir(t.0.join("d")).unwrap();
        std::fs::write(t.0.join("d").join("f"), [0u8; 10]).unwrap();
        std::fs::write(t.0.join("g"), [0u8; 5]).unwrap();
        let s = tree_stats(&t.0, &AtomicBool::new(false));
        assert_eq!(s, DirStats { bytes: 15, files: 2, dirs: 1, skipped: 0 });
        let missing = tree_stats(&t.0.join("missing"), &AtomicBool::new(false));
        assert_eq!(missing, DirStats { skipped: 1, ..DirStats::default() });
    }
}
