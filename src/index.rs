//! The system-wide file index behind the search palette.
//!
//! Every file and folder on the indexed drives is one [`Node`]: a name in a shared UTF-8
//! arena, a link to its parent folder, a few attribute flags and the modified time. Full
//! paths are rebuilt from parent links, so 2 million entries take roughly 70 MB.
//!
//! The index is crawled in parallel at background I/O priority, saved to
//! `%LOCALAPPDATA%\Ferrule\index.bin` so search works immediately on the next start, and
//! kept current by a recursive change watcher on each root: changed folders are re-read and
//! reconciled with what the index has.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fs::{ATTR_HIDDEN, ATTR_REPARSE, ATTR_SYSTEM};

pub const F_DIR: u16 = 1;
pub const F_HIDDEN: u16 = 2;
pub const F_SYSTEM: u16 = 4;
/// The name has non-ASCII characters (matching must use full Unicode lowercasing).
pub const F_NON_ASCII: u16 = 8;
pub const F_DELETED: u16 = 16;
/// A junction / symbolic link: indexed, never followed.
pub const F_LINK: u16 = 32;

pub const NO_PARENT: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    /// Offset of the name in [`Index::names`].
    pub name: u32,
    pub parent: u32,
    pub len: u16,
    pub flags: u16,
    /// Last modified, seconds since 1970 (0 = unknown).
    pub mtime: u32,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & F_DIR != 0
    }
    pub fn is_deleted(&self) -> bool {
        self.flags & F_DELETED != 0
    }
}

#[derive(Default)]
pub struct Index {
    pub names: Vec<u8>,
    pub nodes: Vec<Node>,
    /// Folders by (parent, hash of lower-case name), for resolving paths from change events.
    dirs: HashMap<(u32, u64), u32>,
    pub deleted: usize,
}

fn name_hash(name: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if name.is_ascii() {
        for b in name.bytes() {
            b.to_ascii_lowercase().hash(&mut h);
        }
    } else {
        for b in name.to_lowercase().bytes() {
            b.hash(&mut h);
        }
    }
    h.finish()
}

fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!(a.is_ascii() && b.is_ascii()) && a.to_lowercase() == b.to_lowercase())
}

pub fn flags_from_attrs(attrs: u32, is_dir: bool, name: &str) -> u16 {
    let mut f = 0;
    if is_dir {
        f |= F_DIR;
    }
    if attrs & ATTR_HIDDEN != 0 {
        f |= F_HIDDEN;
    }
    if attrs & ATTR_SYSTEM != 0 {
        f |= F_SYSTEM;
    }
    if attrs & ATTR_REPARSE != 0 {
        f |= F_LINK;
    }
    if !name.is_ascii() {
        f |= F_NON_ASCII;
    }
    f
}

fn mtime_secs(t: Option<SystemTime>) -> u32 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs().min(u32::MAX as u64) as u32).unwrap_or(0)
}

/// Path components after the root, lower-cased for comparison.
fn components_after<'a>(path: &'a Path, root: &Path) -> Option<Vec<&'a str>> {
    let mut p = path.components();
    for rc in root.components() {
        let pc = p.next()?;
        let (a, b) = (rc.as_os_str().to_string_lossy(), pc.as_os_str().to_string_lossy());
        let normal = |c: &Component| matches!(c, Component::Normal(_) | Component::Prefix(_));
        if normal(&rc) && !same_name(&a, &b) {
            return None;
        }
    }
    p.map(|c| c.as_os_str().to_str()).collect()
}

impl Index {
    pub fn len(&self) -> usize {
        self.nodes.len() - self.deleted
    }

    pub fn name(&self, i: u32) -> &str {
        let n = &self.nodes[i as usize];
        // Names are only ever written from &str.
        std::str::from_utf8(&self.names[n.name as usize..n.name as usize + n.len as usize]).unwrap_or("")
    }

    pub fn path(&self, i: u32) -> PathBuf {
        let mut chain = Vec::new();
        let mut cur = i;
        while cur != NO_PARENT {
            chain.push(cur);
            cur = self.nodes[cur as usize].parent;
        }
        let mut path = PathBuf::new();
        for &n in chain.iter().rev() {
            path.push(self.name(n));
        }
        path
    }

    /// The folder holding `i`, as text (for display).
    pub fn parent_path(&self, i: u32) -> PathBuf {
        match self.nodes[i as usize].parent {
            NO_PARENT => PathBuf::new(),
            p => self.path(p),
        }
    }

    fn push_name(&mut self, name: &str) -> (u32, u16) {
        // Windows names are at most 255 UTF-16 units, so 765 bytes; keep u16 safe anyway.
        let mut end = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let off = self.names.len() as u32;
        self.names.extend_from_slice(&name.as_bytes()[..end]);
        (off, end as u16)
    }

    pub fn add(&mut self, parent: u32, name: &str, flags: u16, mtime: u32) -> u32 {
        let (off, len) = self.push_name(name);
        let i = self.nodes.len() as u32;
        self.nodes.push(Node { name: off, parent, len, flags, mtime });
        if flags & F_DIR != 0 {
            self.dirs.insert((parent, name_hash(name)), i);
        }
        i
    }

    /// Adds (or finds) a root such as `C:\` or any folder.
    pub fn add_root(&mut self, root: &Path) -> u32 {
        if let Some(i) = self.root_of(root) {
            return i;
        }
        self.add(NO_PARENT, &root.to_string_lossy(), F_DIR, 0)
    }

    pub fn roots(&self) -> Vec<u32> {
        (0..self.nodes.len() as u32).filter(|&i| self.nodes[i as usize].parent == NO_PARENT && !self.nodes[i as usize].is_deleted()).collect()
    }

    fn root_of(&self, root: &Path) -> Option<u32> {
        self.roots().into_iter().find(|&r| crate::fs::same_path_lexical(Path::new(self.name(r)), root))
    }

    /// The live child folder `name` of `parent`.
    fn child_dir(&self, parent: u32, name: &str) -> Option<u32> {
        let hit = self.dirs.get(&(parent, name_hash(name))).copied();
        if let Some(i) = hit {
            let n = &self.nodes[i as usize];
            if !n.is_deleted() && n.parent == parent && same_name(self.name(i), name) {
                return Some(i);
            }
        }
        None
    }

    /// The node of an indexed folder, from its full path.
    pub fn lookup_dir(&self, path: &Path) -> Option<u32> {
        // The deepest root that contains the path (roots may be nested in tests).
        let mut best: Option<(u32, Vec<&str>)> = None;
        for r in self.roots() {
            if let Some(rest) = components_after(path, Path::new(self.name(r))) {
                if best.as_ref().is_none_or(|(_, b)| rest.len() < b.len()) {
                    best = Some((r, rest));
                }
            }
        }
        let (mut cur, rest) = best?;
        for c in rest {
            cur = self.child_dir(cur, c)?;
        }
        Some(cur)
    }

    /// Marks nodes deleted, along with everything inside deleted folders.
    pub fn delete(&mut self, gone: &[u32]) {
        if gone.is_empty() {
            return;
        }
        let mut any_dir = false;
        for &i in gone {
            let n = &mut self.nodes[i as usize];
            if !n.is_deleted() {
                n.flags |= F_DELETED;
                self.deleted += 1;
                any_dir |= n.is_dir();
            }
        }
        if !any_dir {
            return;
        }
        // Children always come after their parent, so one forward pass covers subtrees.
        let first = *gone.iter().min().unwrap_or(&0) as usize;
        for i in first..self.nodes.len() {
            let p = self.nodes[i].parent;
            if p != NO_PARENT && self.nodes[p as usize].is_deleted() && !self.nodes[i].is_deleted() {
                self.nodes[i].flags |= F_DELETED;
                self.deleted += 1;
            }
        }
    }

    /// Drops deleted nodes and their names (after many changes).
    pub fn compact(&mut self) {
        let mut out = Index::default();
        let mut map = vec![NO_PARENT; self.nodes.len()];
        for (i, n) in self.nodes.iter().enumerate() {
            if n.is_deleted() || (n.parent != NO_PARENT && map[n.parent as usize] == NO_PARENT) {
                continue;
            }
            let parent = if n.parent == NO_PARENT { NO_PARENT } else { map[n.parent as usize] };
            map[i] = out.add(parent, self.name(i as u32), n.flags, n.mtime);
        }
        *self = out;
    }

    /// Live children of each folder in `dirs` (one pass over the index).
    fn children_of(&self, dirs: &HashSet<u32>) -> HashMap<u32, Vec<u32>> {
        let mut out: HashMap<u32, Vec<u32>> = dirs.iter().map(|&d| (d, Vec::new())).collect();
        for (i, n) in self.nodes.iter().enumerate() {
            if !n.is_deleted() {
                if let Some(v) = out.get_mut(&n.parent) {
                    v.push(i as u32);
                }
            }
        }
        out
    }

    // ---- persistence --------------------------------------------------------------------

    const MAGIC: &'static [u8; 4] = b"FRIX";
    const VERSION: u32 = 1;

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("bin.tmp");
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            w.write_all(Self::MAGIC)?;
            w.write_all(&Self::VERSION.to_le_bytes())?;
            let live: Vec<(usize, &Node)> = self.nodes.iter().enumerate().collect();
            w.write_all(&(live.len() as u32).to_le_bytes())?;
            w.write_all(&(self.names.len() as u64).to_le_bytes())?;
            for (_, n) in &live {
                w.write_all(&n.name.to_le_bytes())?;
                w.write_all(&n.parent.to_le_bytes())?;
                w.write_all(&n.len.to_le_bytes())?;
                w.write_all(&n.flags.to_le_bytes())?;
                w.write_all(&n.mtime.to_le_bytes())?;
            }
            w.write_all(&self.names)?;
            w.flush()?;
        }
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &Path) -> Option<Index> {
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.read_to_end(&mut bytes).ok()?;
        let mut pos = 0usize;
        let mut take = |n: usize| -> Option<&[u8]> {
            let s = bytes.get(pos..pos + n)?;
            pos += n;
            Some(s)
        };
        if take(4)? != Self::MAGIC {
            return None;
        }
        let u32_at = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
        if u32_at(take(4)?) != Self::VERSION {
            return None;
        }
        let count = u32_at(take(4)?) as usize;
        let names_len = u64::from_le_bytes(take(8)?.try_into().ok()?) as usize;
        let mut nodes = Vec::with_capacity(count);
        for _ in 0..count {
            let b = take(16)?;
            nodes.push(Node {
                name: u32_at(&b[0..4]),
                parent: u32_at(&b[4..8]),
                len: u16::from_le_bytes([b[8], b[9]]),
                flags: u16::from_le_bytes([b[10], b[11]]),
                mtime: u32_at(&b[12..16]),
            });
        }
        let names = take(names_len)?.to_vec();
        // Reject anything inconsistent rather than trusting it.
        let mut index = Index { names, nodes: Vec::new(), dirs: HashMap::new(), deleted: 0 };
        for (i, n) in nodes.iter().enumerate() {
            let in_range = (n.name as usize + n.len as usize) <= index.names.len();
            let parent_ok = n.parent == NO_PARENT || (n.parent as usize) < i;
            if !in_range || !parent_ok || std::str::from_utf8(&index.names[n.name as usize..n.name as usize + n.len as usize]).is_err() {
                return None;
            }
        }
        index.nodes = nodes;
        for i in 0..index.nodes.len() {
            let n = index.nodes[i];
            if n.is_deleted() {
                index.deleted += 1;
            } else if n.is_dir() {
                let h = name_hash(index.name(i as u32));
                index.dirs.insert((n.parent, h), i as u32);
            }
        }
        Some(index)
    }
}

// ---- crawling -------------------------------------------------------------------------

/// Folders never indexed: by path relative to the drive root (any drive), or full paths.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    r"$Recycle.Bin",
    r"System Volume Information",
    r"$WinREAgent",
    r"Config.Msi",
    r"Windows\WinSxS",
    r"Windows\Installer",
    r"Windows\servicing",
    r"Windows\SoftwareDistribution",
];

/// Exclusion rules, compared case-insensitively against full paths.
#[derive(Clone, Debug, Default)]
pub struct Excludes {
    /// Lower-case paths relative to a drive root (`windows\winsxs`).
    relative: Vec<String>,
    /// Lower-case full paths (`d:\games\cache`).
    full: Vec<String>,
}

impl Excludes {
    pub fn new(user: &[PathBuf]) -> Self {
        let relative = DEFAULT_EXCLUDES.iter().map(|s| s.to_lowercase()).collect();
        let full = user.iter().map(|p| p.to_string_lossy().trim_end_matches('\\').to_lowercase()).collect();
        Excludes { relative, full }
    }

    pub fn excluded(&self, path: &Path) -> bool {
        let s = path.to_string_lossy().to_lowercase();
        let s = s.trim_end_matches('\\');
        if self.full.iter().any(|f| s == f || s.starts_with(&format!("{f}\\"))) {
            return true;
        }
        // "C:\Windows\WinSxS" -> "windows\winsxs"
        let rest = match s.as_bytes() {
            [_, b':', b'\\', ..] => &s[3..],
            _ => return false,
        };
        self.relative.iter().any(|r| rest == r || rest.starts_with(&format!("{r}\\")))
    }
}

/// One directory's entries: (name, flags, mtime, recurse into it).
type Listing = Vec<(String, u16, u32, bool)>;

fn list_dir(dir: &Path, excludes: &Excludes) -> std::io::Result<Listing> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let Ok(md) = entry.metadata() else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let attrs = crate::fs::attributes(&md);
        let link = attrs & ATTR_REPARSE != 0 || md.file_type().is_symlink();
        let is_dir = md.is_dir() || (link && {
            use std::os::windows::fs::FileTypeExt;
            md.file_type().is_symlink_dir()
        });
        if is_dir && excludes.excluded(&dir.join(&name)) {
            continue;
        }
        let flags = flags_from_attrs(attrs, is_dir, &name) | if link { F_LINK } else { 0 };
        out.push((name, flags, mtime_secs(md.modified().ok()), is_dir && !link));
    }
    Ok(out)
}

/// Crawls `root_path` (already added as node `root`) into `index` with several threads.
/// `progress` counts entries added. Stops early when `cancel` is set.
pub fn crawl(index: &RwLock<Index>, root: u32, root_path: &Path, excludes: &Excludes, cancel: &AtomicBool, progress: &AtomicUsize) {
    struct Queue {
        work: Vec<(PathBuf, u32)>,
        busy: usize,
    }
    let queue = Mutex::new(Queue { work: vec![(root_path.to_path_buf(), root)], busy: 0 });
    let wake = Condvar::new();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                crate::win::background_io_priority();
                loop {
                    let (dir, node) = {
                        let mut q = queue.lock().unwrap();
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Some(w) = q.work.pop() {
                                q.busy += 1;
                                break w;
                            }
                            if q.busy == 0 {
                                wake.notify_all();
                                return;
                            }
                            q = wake.wait(q).unwrap();
                        }
                    };
                    let listing = list_dir(&dir, excludes).unwrap_or_default();
                    let mut subdirs = Vec::new();
                    {
                        let mut ix = index.write().unwrap();
                        for (name, flags, mtime, recurse) in &listing {
                            let i = ix.add(node, name, *flags, *mtime);
                            if *recurse {
                                subdirs.push((dir.join(name), i));
                            }
                        }
                    }
                    progress.fetch_add(listing.len(), Ordering::Relaxed);
                    let mut q = queue.lock().unwrap();
                    q.work.extend(subdirs);
                    q.busy -= 1;
                    wake.notify_all();
                }
            });
        }
    });
}

/// Re-reads changed folders and brings the index in line: new items are added (new folders
/// crawled), missing ones deleted, existing ones keep their node (so their children stay).
pub fn reconcile(index: &RwLock<Index>, changed: &HashSet<PathBuf>, excludes: &Excludes) {
    // Resolve each folder to the nearest indexed ancestor (a brand new folder is picked up
    // by re-reading its parent).
    let mut dirs: HashMap<u32, PathBuf> = HashMap::new();
    {
        let ix = index.read().unwrap();
        for p in changed {
            if excludes.excluded(p) {
                continue;
            }
            let mut cur = Some(p.as_path());
            while let Some(c) = cur {
                if let Some(i) = ix.lookup_dir(c) {
                    dirs.insert(i, c.to_path_buf());
                    break;
                }
                cur = c.parent();
            }
        }
    }
    if dirs.is_empty() {
        return;
    }
    let keys: HashSet<u32> = dirs.keys().copied().collect();
    let children = index.read().unwrap().children_of(&keys);
    let mut new_dirs = Vec::new();
    for (dir, path) in &dirs {
        let listing = match list_dir(path, excludes) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                index.write().unwrap().delete(&[*dir]);
                continue;
            }
            Err(_) => continue,
        };
        let mut ix = index.write().unwrap();
        if ix.nodes[*dir as usize].is_deleted() {
            continue;
        }
        let mut existing: HashMap<String, u32> =
            children[dir].iter().map(|&c| (ix.name(c).to_lowercase(), c)).collect();
        for (name, flags, mtime, recurse) in listing {
            match existing.remove(&name.to_lowercase()) {
                Some(c) if ix.nodes[c as usize].is_dir() == (flags & F_DIR != 0) => {
                    let n = &mut ix.nodes[c as usize];
                    n.flags = flags;
                    n.mtime = mtime;
                    if ix.name(c) != name {
                        // Only the case changed.
                        let (off, len) = ix.push_name(&name);
                        let n = &mut ix.nodes[c as usize];
                        (n.name, n.len) = (off, len);
                    }
                }
                other => {
                    if let Some(c) = other {
                        ix.delete(&[c]);
                    }
                    let i = ix.add(*dir, &name, flags, mtime);
                    if recurse {
                        new_dirs.push((path.join(&name), i));
                    }
                }
            }
        }
        let gone: Vec<u32> = existing.into_values().collect();
        ix.delete(&gone);
    }
    let cancel = AtomicBool::new(false);
    let progress = AtomicUsize::new(0);
    for (path, node) in new_dirs {
        crawl(index, node, &path, excludes, &cancel, &progress);
    }
}

// ---- the service ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Reading the saved index.
    Loading,
    /// Crawling; results may be incomplete (or from the last run).
    Scanning { root: String },
    Ready,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub phase: Phase,
    pub items: usize,
}

/// Where the index lives (`FERRULE_CONFIG_DIR` keeps tests and dev runs separate).
pub fn index_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("FERRULE_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("index.bin"));
    }
    dirs::data_local_dir().map(|d| d.join("Ferrule").join("index.bin"))
}

/// What to index.
#[derive(Clone, Debug, PartialEq)]
pub struct Scope {
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<PathBuf>,
}

impl Scope {
    /// Fixed drives (or the drives the user chose), minus exclusions.
    pub fn from_prefs(p: &crate::prefs::Prefs) -> Scope {
        let roots = match &p.index_drives {
            Some(list) => list.clone(),
            None => crate::win::drives()
                .into_iter()
                .filter(|d| d.kind == crate::fs::DriveKind::Fixed && d.connected)
                .map(|d| d.root)
                .collect(),
        };
        Scope { roots, excludes: p.index_excludes.clone() }
    }
}

/// The running index: shared with search threads, updated by its own thread.
pub struct IndexService {
    pub index: Arc<RwLock<Index>>,
    status: Arc<Mutex<Status>>,
    progress: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    /// Bumped whenever the contents change (so open results can refresh).
    pub generation: Arc<AtomicUsize>,
}

impl IndexService {
    pub fn status(&self) -> Status {
        let mut s = self.status.lock().unwrap().clone();
        if matches!(s.phase, Phase::Scanning { .. }) {
            s.items = s.items.max(self.progress.load(Ordering::Relaxed));
        }
        s
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Loads the saved index, rescans `scope` in the background and then follows changes.
    /// `changed` is called (from a background thread) when the status or contents change.
    pub fn start(scope: Scope, store: Option<PathBuf>, changed: impl Fn() + Send + Sync + 'static) -> IndexService {
        let svc = IndexService {
            index: Arc::new(RwLock::new(Index::default())),
            status: Arc::new(Mutex::new(Status { phase: Phase::Loading, items: 0 })),
            progress: Arc::new(AtomicUsize::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicUsize::new(0)),
        };
        let (index, status, progress, stop, generation) =
            (svc.index.clone(), svc.status.clone(), svc.progress.clone(), svc.stop.clone(), svc.generation.clone());
        let changed = Arc::new(changed);
        std::thread::Builder::new()
            .name("ferrule-index".into())
            .spawn(move || run(scope, store, index, status, progress, stop, generation, changed))
            .expect("spawn index thread");
        svc
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    scope: Scope,
    store: Option<PathBuf>,
    live: Arc<RwLock<Index>>,
    status: Arc<Mutex<Status>>,
    progress: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    generation: Arc<AtomicUsize>,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    crate::win::background_io_priority();
    let excludes = Excludes::new(&scope.excludes);
    let set_status = |phase: Phase, items: usize| {
        *status.lock().unwrap() = Status { phase, items };
        generation.fetch_add(1, Ordering::Relaxed);
        changed();
    };

    // 1. The saved index, if it covers the same roots.
    let saved = store.as_deref().and_then(Index::load).filter(|ix| {
        let roots: Vec<PathBuf> = ix.roots().iter().map(|&r| PathBuf::from(ix.name(r))).collect();
        roots.len() == scope.roots.len() && scope.roots.iter().all(|r| roots.iter().any(|x| crate::fs::same_path_lexical(x, r)))
    });
    let had_snapshot = saved.is_some();
    if let Some(ix) = saved {
        let n = ix.len();
        *live.write().unwrap() = ix;
        set_status(Phase::Scanning { root: String::new() }, n);
    }

    // 2. Watch for changes from now on (applied after the scan, which may have missed them).
    let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
    let mut watchers = Vec::new();
    for root in &scope.roots {
        use notify::Watcher;
        match notify::recommended_watcher(tx.clone()) {
            Ok(mut w) => {
                if w.watch(root, notify::RecursiveMode::Recursive).is_ok() {
                    watchers.push(w);
                }
            }
            Err(e) => eprintln!("ferrule: can't watch {}: {e}", root.display()),
        }
    }
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut rescan = false;
    let drain = |pending: &mut HashSet<PathBuf>, rescan: &mut bool, wait: Duration| {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ev = if left.is_zero() { rx.try_recv().ok() } else { rx.recv_timeout(left).ok() };
            let Some(ev) = ev else { break };
            match ev {
                Ok(ev) => {
                    if ev.need_rescan() {
                        *rescan = true;
                    }
                    for p in ev.paths {
                        if let Some(parent) = p.parent() {
                            pending.insert(parent.to_path_buf());
                        }
                        // A folder whose own contents changed (or that was renamed).
                        pending.insert(p);
                    }
                }
                Err(_) => *rescan = true,
            }
        }
    };

    // 3. Full scan: straight into the live index on first run (results appear as found),
    //    into a fresh one when a saved index is already serving searches.
    let full_scan = |stop: &AtomicBool| -> bool {
        progress.store(0, Ordering::Relaxed);
        let target = if had_snapshot { Arc::new(RwLock::new(Index::default())) } else { live.clone() };
        if !had_snapshot {
            *target.write().unwrap() = Index::default();
        }
        for root in &scope.roots {
            set_status(Phase::Scanning { root: root.display().to_string() }, live.read().unwrap().len());
            let r = target.write().unwrap().add_root(root);
            crawl(&target, r, root, &excludes, stop, &progress);
            if stop.load(Ordering::Relaxed) {
                return false;
            }
        }
        if had_snapshot {
            let fresh = std::mem::take(&mut *target.write().unwrap());
            *live.write().unwrap() = fresh;
        }
        true
    };
    if !full_scan(&stop) {
        return;
    }
    drain(&mut pending, &mut rescan, Duration::ZERO);
    if !pending.is_empty() {
        reconcile(&live, &std::mem::take(&mut pending), &excludes);
    }
    let save = |ix: &Index| {
        if let Some(path) = &store {
            if let Err(e) = ix.save(path) {
                eprintln!("ferrule: couldn't save the search index: {e}");
            }
        }
    };
    {
        let ix = live.read().unwrap();
        save(&ix);
        set_status(Phase::Ready, ix.len());
    }

    // 4. Follow changes: batch them for a second, then reconcile the touched folders.
    let mut dirty_since_save = false;
    let mut last_save = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        drain(&mut pending, &mut rescan, Duration::from_secs(1));
        if rescan {
            // The change buffer overflowed: some events were lost.
            rescan = false;
            pending.clear();
            set_status(Phase::Scanning { root: String::new() }, live.read().unwrap().len());
            reconcile_tree(&live, &excludes, &stop);
            set_status(Phase::Ready, live.read().unwrap().len());
            dirty_since_save = true;
        }
        if !pending.is_empty() {
            reconcile(&live, &std::mem::take(&mut pending), &excludes);
            {
                let mut ix = live.write().unwrap();
                if ix.deleted > 50_000 && ix.deleted * 4 > ix.nodes.len() {
                    ix.compact();
                }
            }
            generation.fetch_add(1, Ordering::Relaxed);
            changed();
            dirty_since_save = true;
        }
        if dirty_since_save && last_save.elapsed() > Duration::from_secs(600) {
            save(&live.read().unwrap());
            dirty_since_save = false;
            last_save = Instant::now();
        }
    }
    if dirty_since_save {
        save(&live.read().unwrap());
    }
    drop(watchers);
}

/// Reconciles every indexed folder (after lost change events).
fn reconcile_tree(index: &RwLock<Index>, excludes: &Excludes, stop: &AtomicBool) {
    let dirs: Vec<PathBuf> = {
        let ix = index.read().unwrap();
        let mut v = Vec::new();
        for i in 0..ix.nodes.len() as u32 {
            let n = ix.nodes[i as usize];
            if n.is_dir() && !n.is_deleted() && n.flags & F_LINK == 0 {
                v.push(ix.path(i));
            }
        }
        v
    };
    for chunk in dirs.chunks(500) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        reconcile(index, &chunk.iter().cloned().collect(), excludes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    fn crawl_dir(root: &Path) -> RwLock<Index> {
        let index = RwLock::new(Index::default());
        let r = index.write().unwrap().add_root(root);
        crawl(&index, r, root, &Excludes::default(), &AtomicBool::new(false), &AtomicUsize::new(0));
        index
    }

    fn names(ix: &Index) -> Vec<String> {
        let mut v: Vec<String> = (0..ix.nodes.len() as u32)
            .filter(|&i| !ix.nodes[i as usize].is_deleted() && ix.nodes[i as usize].parent != NO_PARENT)
            .map(|i| ix.path(i).to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn crawls_and_rebuilds_paths() {
        let t = TempDir::new("index-crawl");
        std::fs::create_dir_all(t.0.as_path().join(r"a\b")).unwrap();
        std::fs::write(t.0.as_path().join(r"a\b\Report.PDF"), "x").unwrap();
        std::fs::write(t.0.as_path().join("café.txt"), "x").unwrap();
        let ix = crawl_dir(t.0.as_path());
        let ix = ix.read().unwrap();
        let root = t.0.as_path().to_string_lossy().into_owned();
        assert_eq!(
            names(&ix),
            vec![format!(r"{root}\a"), format!(r"{root}\a\b"), format!(r"{root}\a\b\Report.PDF"), format!(r"{root}\café.txt")]
        );
        let b = ix.lookup_dir(&t.0.as_path().join(r"A\B")).expect("case-insensitive lookup");
        assert_eq!(ix.path(b), t.0.as_path().join(r"a\b"));
        let cafe = (0..ix.nodes.len() as u32).find(|&i| ix.name(i) == "café.txt").unwrap();
        assert!(ix.nodes[cafe as usize].flags & F_NON_ASCII != 0);
    }

    #[test]
    fn reconcile_follows_changes() {
        let t = TempDir::new("index-reconcile");
        std::fs::create_dir_all(t.0.as_path().join(r"keep\inner")).unwrap();
        std::fs::write(t.0.as_path().join(r"keep\inner\deep.txt"), "x").unwrap();
        std::fs::create_dir_all(t.0.as_path().join("gone")).unwrap();
        std::fs::write(t.0.as_path().join(r"gone\x.txt"), "x").unwrap();
        std::fs::write(t.0.as_path().join("old.txt"), "x").unwrap();
        let index = crawl_dir(t.0.as_path());
        let inner_before = index.read().unwrap().lookup_dir(&t.0.as_path().join(r"keep\inner")).unwrap();

        std::fs::remove_dir_all(t.0.as_path().join("gone")).unwrap();
        std::fs::rename(t.0.as_path().join("old.txt"), t.0.as_path().join("new.txt")).unwrap();
        std::fs::create_dir_all(t.0.as_path().join(r"fresh\sub")).unwrap();
        std::fs::write(t.0.as_path().join(r"fresh\sub\f.txt"), "x").unwrap();
        std::fs::write(t.0.as_path().join(r"keep\added.txt"), "x").unwrap();
        // Change events name the touched paths; a brand-new nested folder resolves upwards.
        let changed: HashSet<PathBuf> =
            [t.0.as_path().to_path_buf(), t.0.as_path().join(r"fresh\sub"), t.0.as_path().join("keep")].into_iter().collect();
        reconcile(&index, &changed, &Excludes::default());

        let ix = index.read().unwrap();
        let root = t.0.as_path().to_string_lossy().into_owned();
        assert_eq!(
            names(&ix),
            [r"fresh", r"fresh\sub", r"fresh\sub\f.txt", r"keep", r"keep\added.txt", r"keep\inner", r"keep\inner\deep.txt", r"new.txt"]
                .iter()
                .map(|s| format!(r"{root}\{s}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(ix.lookup_dir(&t.0.as_path().join(r"keep\inner")), Some(inner_before), "unchanged folders keep their node");
        assert!(ix.lookup_dir(&t.0.as_path().join("gone")).is_none());
    }

    #[test]
    fn saves_loads_and_compacts() {
        let t = TempDir::new("index-save");
        std::fs::create_dir_all(t.0.as_path().join(r"src\deep")).unwrap();
        std::fs::write(t.0.as_path().join(r"src\deep\main.rs"), "x").unwrap();
        std::fs::write(t.0.as_path().join("delete-me.txt"), "x").unwrap();
        let index = crawl_dir(t.0.as_path());
        let file = t.0.as_path().join("store").join("index.bin");
        {
            let mut ix = index.write().unwrap();
            let d = (0..ix.nodes.len() as u32).find(|&i| ix.name(i) == "delete-me.txt").unwrap();
            ix.delete(&[d]);
            ix.save(&file).unwrap();
        }
        let loaded = Index::load(&file).expect("loads");
        assert_eq!(names(&loaded), names(&index.read().unwrap()));
        assert_eq!(loaded.deleted, 1);
        let mut compacted = loaded;
        compacted.compact();
        assert_eq!(compacted.deleted, 0);
        assert_eq!(names(&compacted), names(&index.read().unwrap()));
        assert!(compacted.lookup_dir(&t.0.as_path().join(r"src\deep")).is_some(), "folder lookup rebuilt");
        // Corrupt files are refused, not trusted.
        std::fs::write(&file, b"FRIX\x01\x00\x00\x00\xff\xff\xff\xff").unwrap();
        assert!(Index::load(&file).is_none());
    }

    #[test]
    fn excludes_by_relative_and_full_path() {
        let e = Excludes::new(&[PathBuf::from(r"D:\Games\Cache\")]);
        assert!(e.excluded(Path::new(r"C:\Windows\WinSxS")));
        assert!(e.excluded(Path::new(r"E:\$RECYCLE.BIN\S-1-5")));
        assert!(!e.excluded(Path::new(r"C:\Windows\System32")));
        assert!(e.excluded(Path::new(r"d:\games\cache\x")));
        assert!(!e.excluded(Path::new(r"D:\Games\Cached")));
    }
}
