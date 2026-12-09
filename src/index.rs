//! The system-wide file index behind the search palette.
//!
//! Every file and folder on the indexed drives is one [`Node`]: a name, a link to its parent
//! folder, a few attribute flags and the modified time. Names are stored once each in a
//! [`Names`] table (most names repeat: `index.js`, `README.md`, …), so search matches each
//! distinct name once per keystroke, and full paths are rebuilt from parent links.
//!
//! The index is crawled in parallel at background I/O priority, saved to
//! `%LOCALAPPDATA%\Folio\index.bin` so search works immediately on the next start, and
//! kept current by a recursive change watcher on each root: changed folders are re-read and
//! reconciled with what the index has. On NTFS, the saved index also records each volume's
//! change-journal position, so a start lists again only the folders that changed while
//! Folio wasn't running instead of walking whole drives.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Read, Take, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::fs::{ATTR_HIDDEN, ATTR_REPARSE, ATTR_SYSTEM};
use crate::volume;

pub const F_DIR: u16 = 1;
pub const F_HIDDEN: u16 = 2;
pub const F_SYSTEM: u16 = 4;
/// The name has non-ASCII characters (matching must use full Unicode lowercasing).
pub const F_NON_ASCII: u16 = 8;
pub const F_DELETED: u16 = 16;
/// A junction / symbolic link: indexed, never followed.
pub const F_LINK: u16 = 32;

pub const NO_PARENT: u32 = u32::MAX;

/// A fast hasher for the index's internal tables (keys are small integers and hashes; no
/// untrusted input), after rustc's FxHash.
#[derive(Default, Clone, Copy)]
pub struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(b));
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<Fx>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    /// The name's ID in [`Index::names`].
    pub name: u32,
    pub parent: u32,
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

// ---- names ----------------------------------------------------------------------------

/// Folder names whose contents are rarely what someone is looking for, with how far search
/// pushes their contents down.
const NOISY: &[(&str, i32)] = &[
    ("node_modules", 300),
    (".git", 300),
    ("$recycle.bin", 300),
    ("site-packages", 200),
    ("__pycache__", 250),
    (".cache", 200),
    ("cache", 120),
    ("temp", 150),
    ("tmp", 120),
    ("appdata", 150),
    ("windows", 200),
    ("programdata", 150),
    ("target", 120),
    (".cargo", 150),
    (".rustup", 200),
    ("winsxs", 300),
];

/// How much being inside a folder of this name pushes results down.
pub fn noise_of(name: &str) -> i32 {
    if name.len() > 13 && !name.starts_with('.') {
        return 0;
    }
    match NOISY.iter().find(|(k, _)| name.eq_ignore_ascii_case(k)) {
        Some((_, p)) => *p,
        // Tool and config folders (.vscode, .cargo, …).
        None if name.starts_with('.') => 120,
        None => 0,
    }
}

/// Identifies one name table: a compacted or reloaded index gets a new one, so caches built
/// from an older table are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uid(u64);

impl Default for Uid {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Uid(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The bit for an ASCII letter, digit or common separator (any case); 0 for anything else.
pub fn char_bit(b: u8) -> u64 {
    match b.to_ascii_lowercase() {
        c @ b'a'..=b'z' => 1 << (c - b'a'),
        c @ b'0'..=b'9' => 1 << (26 + c - b'0'),
        b' ' => 1 << 36,
        b'-' => 1 << 37,
        b'_' => 1 << 38,
        b'.' => 1 << 39,
        _ => 0,
    }
}

/// Which ASCII letters, digits and separators `bytes` holds (see [`char_bit`]).
pub fn char_mask(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |m, &b| m | char_bit(b))
}

#[derive(Clone, Copy, Debug, Default)]
struct NameEntry {
    off: u32,
    len: u16,
    /// For non-ASCII names, the length of the lower-case copy stored right after the name
    /// (0 for ASCII names, which are compared case-insensitively in place).
    low_len: u16,
}

/// Each distinct name once, in a UTF-8 arena.
#[derive(Default)]
pub struct Names {
    bytes: Vec<u8>,
    entries: Vec<NameEntry>,
    /// [`noise_of`] for each name, in tens.
    noise: Vec<u8>,
    /// Exact-name hash → ID (collisions just store the name twice).
    lookup: FxMap<u64, u32>,
    /// Every name lower-cased (non-ASCII ones as [`Names::folded`]), each followed by a 0
    /// byte, so search can scan all names for a word in one pass.
    low: Vec<u8>,
    /// Where each name starts in `low`, plus the end.
    low_starts: Vec<u32>,
    /// [`char_mask`] of each lower-cased name.
    masks: Vec<u64>,
    uid: Uid,
}

fn exact_hash(name: &[u8]) -> u64 {
    let mut h = Fx::default();
    h.write(name);
    h.write_u64(name.len() as u64);
    h.finish()
}

impl Names {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, id: u32) -> &str {
        let e = self.entries[id as usize];
        // Names are only ever written from &str (cut at char boundaries).
        std::str::from_utf8(&self.bytes[e.off as usize..e.off as usize + e.len as usize]).unwrap_or("")
    }

    /// The lower-case name, for non-ASCII names only.
    pub fn folded(&self, id: u32) -> Option<&str> {
        let e = self.entries[id as usize];
        if e.low_len == 0 {
            return None;
        }
        let start = e.off as usize + e.len as usize;
        std::str::from_utf8(&self.bytes[start..start + e.low_len as usize]).ok()
    }

    /// All lower-cased names, each followed by a 0 byte (see [`Names::low_start`]).
    pub fn low(&self) -> &[u8] {
        &self.low
    }

    /// Where name `id` starts in [`Names::low`]; `low_start(len())` is the end.
    pub fn low_start(&self, id: usize) -> usize {
        self.low_starts.get(id).map_or(0, |&s| s as usize)
    }

    /// Name `id` lower-cased (ASCII names) or folded (non-ASCII names).
    pub fn low_name(&self, id: u32) -> &[u8] {
        let id = id as usize;
        &self.low[self.low_start(id)..self.low_start(id + 1) - 1]
    }

    /// Which ASCII letters, digits and separators name `id` holds, in any case.
    pub fn mask(&self, id: u32) -> u64 {
        self.masks[id as usize]
    }

    pub fn uid(&self) -> Uid {
        self.uid
    }

    /// Search penalty for results inside a folder with this name.
    pub fn noise(&self, id: u32) -> i32 {
        self.noise[id as usize] as i32 * 10
    }

    fn push(&mut self, name: &str) -> u32 {
        // Windows names are at most 255 UTF-16 units (765 bytes); keep u16 safe anyway.
        let cut = |s: &str| {
            let mut end = s.len().min(u16::MAX as usize);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            end
        };
        let name = &name[..cut(name)];
        let off = self.bytes.len() as u32;
        self.bytes.extend_from_slice(name.as_bytes());
        let mut low_len = 0;
        if self.low_starts.is_empty() {
            self.low_starts.push(0);
        }
        let low_at = self.low.len();
        if name.is_ascii() {
            self.low.extend(name.bytes().map(|b| b.to_ascii_lowercase()));
        } else {
            let low = name.to_lowercase();
            let low = &low[..cut(&low)];
            self.bytes.extend_from_slice(low.as_bytes());
            low_len = low.len() as u16;
            self.low.extend_from_slice(low.as_bytes());
        }
        self.masks.push(char_mask(&self.low[low_at..]));
        self.low.push(0);
        self.low_starts.push(self.low.len() as u32);
        let id = self.entries.len() as u32;
        self.entries.push(NameEntry { off, len: name.len() as u16, low_len });
        self.noise.push((noise_of(name) / 10).min(255) as u8);
        id
    }

    pub fn intern(&mut self, name: &str) -> u32 {
        let h = exact_hash(name.as_bytes());
        if let Some(&id) = self.lookup.get(&h) {
            if self.get(id) == name {
                return id;
            }
            return self.push(name);
        }
        let id = self.push(name);
        self.lookup.insert(h, id);
        id
    }
}

// ---- the index ------------------------------------------------------------------------

/// A root's change-journal position (NTFS), saved with the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub root: u32,
    pub journal: u64,
    pub next: i64,
}

#[derive(Default)]
pub struct Index {
    pub names: Names,
    pub nodes: Vec<Node>,
    /// Folders by (parent, hash of lower-case name), for resolving paths from change events.
    dirs: FxMap<(u32, u64), u32>,
    /// Each folder's children: the contiguous run written when it was listed, plus any added
    /// later.
    runs: FxMap<u32, (u32, u32)>,
    extra: FxMap<u32, Vec<u32>>,
    roots: Vec<u32>,
    /// Folders by (root, file ID), for the change journal (which names folders by ID).
    ids: FxMap<(u32, u64), u32>,
    pub marks: Vec<Mark>,
    /// Identifies the roots and exclusions the index was built with.
    pub scope: u64,
    pub deleted: usize,
    /// Counts nodes whose name changed in place (a case-only rename), for search caches.
    renames: u64,
}

fn name_hash(name: &str) -> u64 {
    if name.is_ascii() {
        let mut h = Fx::default();
        for chunk in name.as_bytes().chunks(8) {
            let mut b = [0u8; 8];
            for (d, s) in b.iter_mut().zip(chunk) {
                *d = s.to_ascii_lowercase();
            }
            h.write_u64(u64::from_le_bytes(b));
        }
        h.write_u64(name.len() as u64);
        h.finish()
    } else {
        exact_hash(name.to_lowercase().as_bytes())
    }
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

/// Path components after the root.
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
        self.names.get(self.nodes[i as usize].name)
    }

    /// Renames node `i` in place.
    pub fn set_name(&mut self, i: u32, name: &str) {
        let id = self.names.intern(name);
        if self.nodes[i as usize].name != id {
            self.nodes[i as usize].name = id;
            self.renames += 1;
        }
    }

    /// Changes whenever a node's name ID may have changed without the node count changing
    /// (with the name table's [`Uid`] and the counts, a cache key for anything built from
    /// node names).
    pub fn renames(&self) -> u64 {
        self.renames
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

    /// Records node `i` in the lookup tables (it is already in `nodes`).
    fn link(&mut self, i: u32) {
        let n = self.nodes[i as usize];
        if n.parent == NO_PARENT {
            if !n.is_deleted() {
                self.roots.push(i);
            }
            return;
        }
        match self.runs.get_mut(&n.parent) {
            Some(run) if run.0 + run.1 == i => run.1 += 1,
            Some(_) => self.extra.entry(n.parent).or_default().push(i),
            None => {
                self.runs.insert(n.parent, (i, 1));
            }
        }
        if n.is_dir() && !n.is_deleted() {
            let h = name_hash(self.name(i));
            self.dirs.insert((n.parent, h), i);
        }
    }

    pub fn add(&mut self, parent: u32, name: &str, flags: u16, mtime: u32) -> u32 {
        let name = self.names.intern(name);
        let i = self.nodes.len() as u32;
        self.nodes.push(Node { name, parent, flags, mtime });
        self.link(i);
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
        self.roots.iter().copied().filter(|&r| !self.nodes[r as usize].is_deleted()).collect()
    }

    pub fn root_of(&self, root: &Path) -> Option<u32> {
        self.roots().into_iter().find(|&r| crate::fs::same_path_lexical(Path::new(self.name(r)), root))
    }

    /// The root above node `i`.
    pub fn root_above(&self, mut i: u32) -> u32 {
        while self.nodes[i as usize].parent != NO_PARENT {
            i = self.nodes[i as usize].parent;
        }
        i
    }

    /// Remembers a folder's file ID (for the change journal).
    pub fn set_id(&mut self, root: u32, id: u64, node: u32) {
        if id != 0 {
            self.ids.insert((root, id), node);
        }
    }

    /// The live folder with file ID `id` under `root`.
    pub fn by_id(&self, root: u32, id: u64) -> Option<u32> {
        self.ids.get(&(root, id)).copied().filter(|&i| !self.nodes[i as usize].is_deleted())
    }

    /// Live children of a folder.
    pub fn children(&self, dir: u32) -> impl Iterator<Item = u32> + '_ {
        let run = self.runs.get(&dir).map_or(0..0, |&(s, n)| s..s + n);
        let extra = self.extra.get(&dir).map(|v| v.as_slice()).unwrap_or(&[]);
        run.chain(extra.iter().copied()).filter(move |&c| {
            let n = &self.nodes[c as usize];
            n.parent == dir && !n.is_deleted()
        })
    }

    /// The live child folder `name` of `parent`.
    fn child_dir(&self, parent: u32, name: &str) -> Option<u32> {
        let i = self.dirs.get(&(parent, name_hash(name))).copied()?;
        let n = &self.nodes[i as usize];
        (!n.is_deleted() && n.parent == parent && same_name(self.name(i), name)).then_some(i)
    }

    /// The node of an indexed folder, from its full path.
    pub fn lookup_dir(&self, path: &Path) -> Option<u32> {
        // The deepest root that contains the path (roots may be nested in tests).
        let mut best: Option<(u32, Vec<&str>)> = None;
        for &r in &self.roots {
            if self.nodes[r as usize].is_deleted() {
                continue;
            }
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
        let mut stack: Vec<u32> = gone.to_vec();
        while let Some(i) = stack.pop() {
            if self.nodes[i as usize].is_deleted() {
                continue;
            }
            let is_dir = self.nodes[i as usize].is_dir();
            if is_dir {
                stack.extend(self.children(i));
            }
            self.nodes[i as usize].flags |= F_DELETED;
            self.deleted += 1;
        }
    }

    /// Rebuilds the lookup tables from `nodes` (after loading).
    fn relink(&mut self) {
        self.dirs.clear();
        self.runs.clear();
        self.extra.clear();
        self.roots.clear();
        self.deleted = 0;
        for i in 0..self.nodes.len() as u32 {
            if self.nodes[i as usize].is_deleted() {
                self.deleted += 1;
            }
            self.link(i);
        }
    }

    /// Drops deleted nodes and unused names (after many changes).
    pub fn compact(&mut self) {
        let mut out = Index { scope: self.scope, ..Index::default() };
        let mut map = vec![NO_PARENT; self.nodes.len()];
        for (i, n) in self.nodes.iter().enumerate() {
            if n.is_deleted() || (n.parent != NO_PARENT && map[n.parent as usize] == NO_PARENT) {
                continue;
            }
            let parent = if n.parent == NO_PARENT { NO_PARENT } else { map[n.parent as usize] };
            map[i] = out.add(parent, self.name(i as u32), n.flags, n.mtime);
        }
        for (&(root, id), &node) in &self.ids {
            if let (Some(&r), Some(&n)) = (map.get(root as usize), map.get(node as usize)) {
                if r != NO_PARENT && n != NO_PARENT {
                    out.ids.insert((r, id), n);
                }
            }
        }
        out.marks = self.marks.iter().filter_map(|m| {
            let &root = map.get(m.root as usize)?;
            (root != NO_PARENT).then_some(Mark { root, ..*m })
        }).collect();
        *self = out;
    }

    /// Replaces everything under `root` with what `fresh` holds under `fresh_root`.
    pub fn replace_subtree(&mut self, root: u32, fresh: &Index, fresh_root: u32) {
        let old: Vec<u32> = self.children(root).collect();
        self.delete(&old);
        self.ids.retain(|&(r, _), _| r != root);
        let mut map = vec![NO_PARENT; fresh.nodes.len()];
        map[fresh_root as usize] = root;
        for (i, n) in fresh.nodes.iter().enumerate() {
            if i as u32 == fresh_root || n.is_deleted() || n.parent == NO_PARENT {
                continue;
            }
            let parent = map[n.parent as usize];
            if parent == NO_PARENT {
                continue;
            }
            map[i] = self.add(parent, fresh.name(i as u32), n.flags, n.mtime);
        }
        for (&(r, id), &node) in &fresh.ids {
            if r == fresh_root && map[node as usize] != NO_PARENT {
                self.ids.insert((root, id), map[node as usize]);
            }
        }
    }

    // ---- persistence --------------------------------------------------------------------

    const MAGIC: &'static [u8; 4] = b"FRIX";
    const VERSION: u32 = 2;

    #[cfg(test)]
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        CacheWriter::claim(path.to_path_buf()).save(self)
    }

    fn write_snapshot(&self, file: std::fs::File) -> std::io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, file);
        w.write_all(Self::MAGIC)?;
        w.write_all(&Self::VERSION.to_le_bytes())?;
        w.write_all(&self.scope.to_le_bytes())?;
        // Names: all lengths, then all bytes.
        w.write_all(&(self.names.len() as u32).to_le_bytes())?;
        for id in 0..self.names.len() as u32 {
            w.write_all(&(self.names.get(id).len() as u16).to_le_bytes())?;
        }
        for id in 0..self.names.len() as u32 {
            w.write_all(self.names.get(id).as_bytes())?;
        }
        w.write_all(&(self.nodes.len() as u32).to_le_bytes())?;
        for n in &self.nodes {
            w.write_all(&n.name.to_le_bytes())?;
            w.write_all(&n.parent.to_le_bytes())?;
            w.write_all(&n.flags.to_le_bytes())?;
            w.write_all(&n.mtime.to_le_bytes())?;
        }
        let ids: Vec<(&(u32, u64), &u32)> = self.ids.iter().filter(|(_, n)| !self.nodes[**n as usize].is_deleted()).collect();
        w.write_all(&(ids.len() as u32).to_le_bytes())?;
        for (&(root, id), &node) in ids {
            w.write_all(&root.to_le_bytes())?;
            w.write_all(&id.to_le_bytes())?;
            w.write_all(&node.to_le_bytes())?;
        }
        w.write_all(&(self.marks.len() as u32).to_le_bytes())?;
        for m in &self.marks {
            w.write_all(&m.root.to_le_bytes())?;
            w.write_all(&m.journal.to_le_bytes())?;
            w.write_all(&m.next.to_le_bytes())?;
        }
        w.flush()
    }

    pub fn load(path: &Path) -> Option<Index> {
        let file = std::fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let mut r = BufReader::with_capacity(1 << 20, file).take(len);
        // Approximate peak memory budget, including decoded tables and their lookup maps.
        let mut budget = 2usize * 1024 * 1024 * 1024;
        let mut b4 = [0u8; 4];
        let mut b8 = [0u8; 8];
        let mut u32_ = |r: &mut Take<BufReader<std::fs::File>>| -> Option<u32> {
            r.read_exact(&mut b4).ok()?;
            Some(u32::from_le_bytes(b4))
        };
        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).ok()?;
        if &magic != Self::MAGIC || u32_(&mut r)? != Self::VERSION {
            return None;
        }
        r.read_exact(&mut b8).ok()?;
        let mut ix = Index { scope: u64::from_le_bytes(b8), ..Index::default() };
        // Names. Reject anything inconsistent rather than trusting it.
        let count = u32_(&mut r)? as usize;
        let lens_len = count.checked_mul(2)?;
        if (lens_len as u64).checked_add(12)? > r.limit() {
            return None;
        }
        budget = budget.checked_sub(count.checked_mul(56)?)?;
        let lens = read_cache_block(&mut r, lens_len, 12)?;
        let total = lens.chunks_exact(2).try_fold(0usize, |sum, b| {
            sum.checked_add(u16::from_le_bytes([b[0], b[1]]) as usize)
        })?;
        // The on-disk name, its folded form, and the contiguous search buffer.
        budget = budget.checked_sub(total.checked_mul(8)?)?;
        let blob = read_cache_block(&mut r, total, 12)?;
        ix.names.entries.try_reserve_exact(count).ok()?;
        ix.names.noise.try_reserve_exact(count).ok()?;
        ix.names.lookup.try_reserve(count).ok()?;
        ix.names.low_starts.try_reserve_exact(count.checked_add(1)?).ok()?;
        ix.names.masks.try_reserve_exact(count).ok()?;
        ix.names.bytes.try_reserve_exact(total).ok()?;
        ix.names.low.try_reserve_exact(total.checked_add(count)?).ok()?;
        let mut at = 0;
        for b in lens.chunks_exact(2) {
            let len = u16::from_le_bytes([b[0], b[1]]) as usize;
            let s = std::str::from_utf8(&blob[at..at + len]).ok()?;
            at += len;
            // Reserve ahead of push so growing the arenas can fail cleanly.
            let folded_capacity = if s.is_ascii() { len } else { len.checked_mul(3)? };
            ix.names.bytes.try_reserve(if s.is_ascii() { len } else { len.checked_add(folded_capacity)? }).ok()?;
            ix.names.low.try_reserve(folded_capacity.checked_add(1)?).ok()?;
            let id = ix.names.push(s);
            ix.names.lookup.entry(exact_hash(s.as_bytes())).or_insert(id);
        }
        drop(lens);
        drop(blob);
        let count = u32_(&mut r)? as usize;
        let names = ix.names.len() as u32;
        budget = budget.checked_sub(count.checked_mul(96)?)?;
        let block = read_cache_block(&mut r, count.checked_mul(14)?, 8)?;
        ix.nodes.try_reserve_exact(count).ok()?;
        for (i, rec) in block.chunks_exact(14).enumerate() {
            let n = Node {
                name: u32::from_le_bytes(rec[0..4].try_into().unwrap()),
                parent: u32::from_le_bytes(rec[4..8].try_into().unwrap()),
                flags: u16::from_le_bytes([rec[8], rec[9]]),
                mtime: u32::from_le_bytes(rec[10..14].try_into().unwrap()),
            };
            if n.name >= names || !(n.parent == NO_PARENT || (n.parent as usize) < i) {
                return None;
            }
            ix.nodes.push(n);
        }
        drop(block);
        let nodes = ix.nodes.len() as u32;
        let count = u32_(&mut r)? as usize;
        if (count as u64).checked_mul(16)?.checked_add(4)? > r.limit() {
            return None;
        }
        budget = budget.checked_sub(count.checked_mul(48)?)?;
        ix.ids.try_reserve(count).ok()?;
        for _ in 0..count {
            let root = u32_(&mut r)?;
            r.read_exact(&mut b8).ok()?;
            let node = u32_(&mut r)?;
            if root >= nodes || node >= nodes {
                return None;
            }
            ix.ids.insert((root, u64::from_le_bytes(b8)), node);
        }
        let count = u32_(&mut r)? as usize;
        if (count as u64).checked_mul(20)? != r.limit() || count.checked_mul(size_of::<Mark>())? > budget {
            return None;
        }
        ix.marks.try_reserve_exact(count).ok()?;
        for _ in 0..count {
            let root = u32_(&mut r)?;
            r.read_exact(&mut b8).ok()?;
            let journal = u64::from_le_bytes(b8);
            r.read_exact(&mut b8).ok()?;
            if root >= nodes {
                return None;
            }
            ix.marks.push(Mark { root, journal, next: i64::from_le_bytes(b8) });
        }
        ix.relink();
        Some(ix)
    }
}

/// Read a section only if it fits in the file and leaves room for later headers.
fn read_cache_block<R: Read>(r: &mut Take<R>, bytes: usize, trailing: u64) -> Option<Vec<u8>> {
    if (bytes as u64).checked_add(trailing)? > r.limit() {
        return None;
    }
    let mut block = Vec::new();
    block.try_reserve_exact(bytes).ok()?;
    block.resize(bytes, 0);
    r.read_exact(&mut block).ok()?;
    Some(block)
}

/// The newest service for a cache path owns publication. An older service can finish
/// staging its snapshot, but can't publish it after its replacement claims the path.
struct CacheWriter {
    path: PathBuf,
    owner: Arc<Mutex<usize>>,
    generation: usize,
}

impl CacheWriter {
    fn claim(path: PathBuf) -> Self {
        static OWNERS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<usize>>>>> = OnceLock::new();
        let mut owners = OWNERS.get_or_init(Default::default).lock().unwrap();
        owners.retain(|_, owner| owner.strong_count() > 0);
        let owner = owners.get(&path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let owner = Arc::new(Mutex::new(0));
            owners.insert(path.clone(), Arc::downgrade(&owner));
            owner
        });
        drop(owners);
        let generation = {
            let mut current = owner.lock().unwrap();
            *current += 1;
            *current
        };
        Self { path, owner, generation }
    }

    fn save(&self, index: &Index) -> std::io::Result<()> {
        if *self.owner.lock().unwrap() != self.generation {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let (temp, file) = loop {
            let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temp = self.path.with_extension(format!("bin.{}.{seq}.tmp", std::process::id()));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => break (temp, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = index.write_snapshot(file).and_then(|()| self.publish(&temp));
        // The temp file remains if writing failed or a newer writer took over.
        let _ = std::fs::remove_file(&temp);
        result
    }

    fn publish(&self, temp: &Path) -> std::io::Result<()> {
        // Serialize only publication. Writing the snapshot stays outside the lock.
        let owner = self.owner.lock().unwrap();
        if *owner == self.generation {
            std::fs::rename(temp, &self.path)?;
        }
        Ok(())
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
    /// Lower-case paths relative to a drive root (`windows\winsxs`), and the same with `\`.
    relative: Vec<(String, String)>,
    /// Lower-case full paths (`d:\games\cache`), and the same with `\`.
    full: Vec<(String, String)>,
    /// The user's excluded folders as given (same order as `full`).
    full_given: Vec<PathBuf>,
    /// Lower-case file name endings with the dot (`.pek`, `.tar.gz`); folders never match.
    exts: Vec<String>,
    /// Lower-case folder names (`node_modules`) left out wherever they are, and as typed.
    names: Vec<(String, String)>,
}

/// Why a path is left out of the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotIndexed {
    /// A Windows system folder that is never indexed (`Windows\WinSxS`).
    System(&'static str),
    /// A folder the user excluded (the path itself or one of its parents).
    Folder(PathBuf),
    /// A folder on the way has an excluded name (as the user typed it).
    Name(String),
    /// A file with an excluded extension (`.pek`).
    FileType(String),
    /// Not on a drive (or folder) Quickdraw indexes.
    OutsideRoots,
}

impl NotIndexed {
    /// "excluded by name node_modules" (for the details pane).
    pub fn describe(&self) -> String {
        match self {
            NotIndexed::System(r) => format!("Windows system folder ({r}), always skipped"),
            NotIndexed::Folder(p) => format!("excluded folder {}", p.display()),
            NotIndexed::Name(n) => format!("excluded by name {n}"),
            NotIndexed::FileType(e) => format!("excluded file type {e}"),
            NotIndexed::OutsideRoots => "not on a drive Quickdraw indexes".to_string(),
        }
    }
}

impl Excludes {
    pub fn new(user: &[PathBuf]) -> Self {
        let pair = |s: String| {
            let slash = format!("{s}\\");
            (s, slash)
        };
        let relative = DEFAULT_EXCLUDES.iter().map(|s| pair(s.to_lowercase())).collect();
        let full = user.iter().map(|p| pair(p.to_string_lossy().trim_end_matches('\\').to_lowercase())).collect();
        Excludes { relative, full, full_given: user.to_vec(), exts: Vec::new(), names: Vec::new() }
    }

    /// Also leaves out files with these extensions (as stored in prefs: lower-case, no dot).
    pub fn with_extensions(mut self, exts: &[String]) -> Self {
        self.exts = exts.iter().filter(|e| !e.is_empty()).map(|e| format!(".{}", e.to_lowercase())).collect();
        self
    }

    /// Also leaves out every folder with one of these names, wherever it is.
    pub fn with_names(mut self, names: &[String]) -> Self {
        self.names = names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).map(|n| (n.to_lowercase(), n.to_string())).collect();
        self
    }

    /// The extension rule (`.pek`) leaving out a file named `name`.
    fn file_rule(&self, name: &str) -> Option<&str> {
        if self.exts.is_empty() {
            return None;
        }
        let name = name.to_lowercase();
        self.exts.iter().find(|e| name.len() > e.len() && name.ends_with(e.as_str())).map(|e| e.as_str())
    }

    /// A file named `name` is left out by its extension.
    pub fn excluded_file(&self, name: &str) -> bool {
        self.file_rule(name).is_some()
    }

    /// The folder rule leaving out `path` (a folder, or anything inside an excluded folder).
    /// `skip_last` ignores the last component for name rules (it is a file, not a folder).
    fn folder_rule(&self, path: &Path, skip_last: bool) -> Option<NotIndexed> {
        let s = path.to_string_lossy().to_lowercase();
        let s = s.trim_end_matches('\\');
        if let Some(i) = self.full.iter().position(|(f, fs)| s == f || s.starts_with(fs.as_str())) {
            return Some(NotIndexed::Folder(self.full_given[i].clone()));
        }
        // Any folder on the way named like an excluded one (past the drive or \\server\share).
        if !self.names.is_empty() {
            let skip = if s.starts_with(r"\\") { 4 } else { 1 };
            let mut parts = s.split('\\').skip(skip).peekable();
            while let Some(part) = parts.next() {
                if skip_last && parts.peek().is_none() {
                    break;
                }
                if let Some((_, given)) = self.names.iter().find(|(n, _)| n == part) {
                    return Some(NotIndexed::Name(given.clone()));
                }
            }
        }
        // "C:\Windows\WinSxS" -> "windows\winsxs"
        let rest = match s.as_bytes() {
            [_, b':', b'\\', ..] => &s[3..],
            _ => return None,
        };
        let i = self.relative.iter().position(|(r, rs)| rest == r || rest.starts_with(rs.as_str()))?;
        Some(NotIndexed::System(DEFAULT_EXCLUDES[i]))
    }

    pub fn excluded(&self, path: &Path) -> bool {
        self.folder_rule(path, false).is_some()
    }

    /// Why `path` (a folder when `is_dir`) is left out by these rules, if it is.
    pub fn reason(&self, path: &Path, is_dir: bool) -> Option<NotIndexed> {
        if let Some(r) = self.folder_rule(path, !is_dir) {
            return Some(r);
        }
        if is_dir {
            return None;
        }
        let name = path.file_name()?.to_string_lossy();
        self.file_rule(&name).map(|e| NotIndexed::FileType(e.to_string()))
    }
}

/// Why Quickdraw doesn't index `path` with these settings (`None`: it does, or should once
/// a scan reaches it). `fixed` says whether a drive root is a fixed drive (indexed when the
/// user hasn't chosen drives).
pub fn not_indexed(p: &crate::prefs::Prefs, path: &Path, is_dir: bool, fixed: impl Fn(&Path) -> bool) -> Option<NotIndexed> {
    let under = |root: &Path| {
        let r = root.to_string_lossy().trim_end_matches('\\').to_lowercase();
        let s = path.to_string_lossy().to_lowercase();
        s == r || s.starts_with(&format!("{r}\\"))
    };
    let in_roots = match &p.index_drives {
        Some(list) => list.iter().any(|r| under(r)),
        None => path.components().next().is_some_and(|c| match c {
            std::path::Component::Prefix(pre) if matches!(pre.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)) => {
                let mut root = PathBuf::from(pre.as_os_str());
                root.push("\\");
                fixed(&root)
            }
            _ => false,
        }),
    };
    if !in_roots {
        return Some(NotIndexed::OutsideRoots);
    }
    Excludes::new(&p.index_excludes).with_extensions(&p.index_exclude_exts).with_names(&p.index_exclude_names).reason(path, is_dir)
}

/// One directory entry for the index.
struct Item {
    name: String,
    flags: u16,
    mtime: u32,
    /// A real folder to descend into (not a link).
    recurse: bool,
    id: u64,
}

fn list_dir(dir: &Path, excludes: &Excludes) -> std::io::Result<Vec<Item>> {
    let mut out = Vec::new();
    for e in volume::list(dir)? {
        let is_dir = e.attrs & volume::ATTR_DIRECTORY != 0;
        if if is_dir { excludes.excluded(&dir.join(&e.name)) } else { excludes.excluded_file(&e.name) } {
            continue;
        }
        let flags = flags_from_attrs(e.attrs, is_dir, &e.name);
        let recurse = is_dir && flags & F_LINK == 0;
        out.push(Item { name: e.name, flags, mtime: e.mtime, recurse, id: e.id });
    }
    Ok(out)
}

/// Crawls `root_path` (already added as node `node`, inside index root `root`) into `index`
/// with several threads. `progress` counts entries added. Stops early when `cancel` is set.
pub fn crawl(index: &RwLock<Index>, root: u32, node: u32, root_path: &Path, excludes: &Excludes, cancel: &AtomicBool, progress: &AtomicUsize) {
    struct Queue {
        work: Vec<(PathBuf, u32)>,
        busy: usize,
    }
    let queue = Mutex::new(Queue { work: vec![(root_path.to_path_buf(), node)], busy: 0 });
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
                                wake.notify_all();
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
                        // A parent reconciled later in the batch may have deleted
                        // this node after the crawl was queued.
                        if !ix.nodes[node as usize].is_deleted() {
                            for item in &listing {
                                let i = ix.add(node, &item.name, item.flags, item.mtime);
                                if item.recurse {
                                    ix.set_id(root, item.id, i);
                                    subdirs.push((dir.join(&item.name), i));
                                }
                            }
                            progress.fetch_add(listing.len(), Ordering::Relaxed);
                        }
                    }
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
/// crawled), missing ones deleted, existing ones keep their node (so their children stay)
/// unless the folder was replaced by a different one of the same name.
pub fn reconcile(index: &RwLock<Index>, changed: &HashSet<PathBuf>, excludes: &Excludes, cancel: &AtomicBool) {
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
    // Reconcile parents first so a replacement invalidates old descendants before
    // we read them. The new parent's crawl will pick up its current contents.
    let mut dirs: Vec<_> = dirs.into_iter().collect();
    dirs.sort_unstable_by_key(|(_, path)| path.components().count());
    let mut new_dirs = Vec::new();
    for (dir, path) in &dirs {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // Disk I/O happens outside the lock.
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
        let root = ix.root_above(*dir);
        let mut existing: HashMap<String, u32> = ix.children(*dir).map(|c| (ix.name(c).to_lowercase(), c)).collect();
        for item in listing {
            let old = existing.remove(&item.name.to_lowercase());
            let same = old.is_some_and(|c| {
                let n = ix.nodes[c as usize];
                let kind = |f: u16| f & (F_DIR | F_LINK);
                // A folder replaced by another of the same name has a different file ID.
                kind(n.flags) == kind(item.flags) && (!item.recurse || item.id == 0 || ix.ids.get(&(root, item.id)) == Some(&c))
            });
            match old {
                Some(c) if same => {
                    // Only the case may have changed.
                    ix.set_name(c, &item.name);
                    let n = &mut ix.nodes[c as usize];
                    n.flags = item.flags;
                    n.mtime = item.mtime;
                }
                other => {
                    if let Some(c) = other {
                        ix.delete(&[c]);
                    }
                    let i = ix.add(*dir, &item.name, item.flags, item.mtime);
                    if item.recurse {
                        ix.set_id(root, item.id, i);
                        new_dirs.push((root, path.join(&item.name), i));
                    }
                }
            }
        }
        let gone: Vec<u32> = existing.into_values().collect();
        ix.delete(&gone);
    }
    let progress = AtomicUsize::new(0);
    for (root, path, node) in new_dirs {
        crawl(index, root, node, &path, excludes, cancel, &progress);
    }
}

/// Lists again the folders under `root` that the change journal says changed since `mark`.
/// Returns the journal position read up to, or `None` when the journal can't tell (the root
/// must be walked again).
fn catch_up(index: &RwLock<Index>, root: u32, root_path: &Path, mark: Mark, excludes: &Excludes, stop: &AtomicBool) -> Option<i64> {
    // More changed folders than this and a walk is about as fast.
    const MAX_FOLDERS: usize = 200_000;
    let (ids, next) = volume::changed_folders(root_path, mark.journal, mark.next, MAX_FOLDERS).ok()?;
    let paths: HashSet<PathBuf> = {
        let ix = index.read().unwrap();
        ids.iter().filter_map(|&id| ix.by_id(root, id)).map(|i| ix.path(i)).collect()
    };
    for chunk in paths.into_iter().collect::<Vec<_>>().chunks(500) {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        reconcile(index, &chunk.iter().cloned().collect(), excludes, stop);
    }
    Some(next)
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

/// Where the index lives (`FOLIO_CONFIG_DIR` keeps tests and dev runs separate).
pub fn index_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("FOLIO_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("index.bin"));
    }
    dirs::data_local_dir().map(|d| d.join("Folio").join("index.bin"))
}

/// What to index.
#[derive(Clone, Debug, PartialEq)]
pub struct Scope {
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<PathBuf>,
    /// File extensions left out (lower-case, no dot).
    pub exclude_exts: Vec<String>,
    /// Folder names left out wherever they are.
    pub exclude_names: Vec<String>,
}

impl Scope {
    /// Fixed drives (or the drives the user chose), minus exclusions.
    pub fn from_prefs(p: &crate::prefs::Prefs) -> Scope {
        let roots = match &p.index_drives {
            Some(list) => list.clone(),
            None => crate::win::fixed_drive_roots(),
        };
        Scope { roots, excludes: p.index_excludes.clone(), exclude_exts: p.index_exclude_exts.clone(), exclude_names: p.index_exclude_names.clone() }
    }

    /// Identifies the roots and exclusions (a saved index built with others is not reused).
    pub fn fingerprint(&self) -> u64 {
        let key = |v: &[PathBuf]| {
            let mut k: Vec<String> = v.iter().map(|p| p.to_string_lossy().trim_end_matches('\\').to_lowercase()).collect();
            k.sort();
            k
        };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key(&self.roots).hash(&mut h);
        key(&self.excludes).hash(&mut h);
        // Only when set, so indexes saved before extensions could be excluded stay valid.
        if !self.exclude_exts.is_empty() {
            let mut exts = self.exclude_exts.clone();
            exts.sort();
            exts.hash(&mut h);
        }
        if !self.exclude_names.is_empty() {
            let mut names: Vec<String> = self.exclude_names.iter().map(|n| n.to_lowercase()).collect();
            names.sort();
            ("names", names).hash(&mut h);
        }
        h.finish()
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

    /// Loads the saved index, catches up with changes (or rescans; always with `rescan`) and
    /// then follows changes. `changed` is called (from a background thread) when the status or
    /// contents change.
    pub fn start(scope: impl FnOnce() -> Scope + Send + 'static, store: Option<PathBuf>, rescan: bool, changed: impl Fn() + Send + Sync + 'static) -> IndexService {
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
        let store = store.map(CacheWriter::claim);
        std::thread::Builder::new()
            .name("folio-index".into())
            .spawn(move || run(scope(), store, rescan, index, status, progress, stop, generation, changed))
            .expect("spawn index thread");
        svc
    }
}

/// Journal samples are keyed by path until committed. Compaction can change the
/// node number of a root between sampling its journal and applying that sample.
fn commit_journal_marks(index: &mut Index, samples: &[(&Path, volume::Journal)]) {
    for (path, journal) in samples {
        let Some(root) = index.root_of(path) else { continue };
        index.marks.retain(|m| m.root != root);
        index.marks.push(Mark { root, journal: journal.id, next: journal.next });
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    scope: Scope,
    store: Option<CacheWriter>,
    force_rescan: bool,
    live: Arc<RwLock<Index>>,
    status: Arc<Mutex<Status>>,
    progress: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    generation: Arc<AtomicUsize>,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    let excludes = Excludes::new(&scope.excludes).with_extensions(&scope.exclude_exts).with_names(&scope.exclude_names);
    let fingerprint = scope.fingerprint();
    let set_status = |phase: Phase, items: usize| {
        *status.lock().unwrap() = Status { phase, items };
        generation.fetch_add(1, Ordering::Relaxed);
        changed();
    };

    // 1. The saved index (read at normal priority: it's one sequential read), if it was
    //    built for the same roots and exclusions.
    let saved = store.as_ref().and_then(|cache| Index::load(&cache.path)).filter(|ix| {
        let roots: Vec<PathBuf> = ix.roots().iter().map(|&r| PathBuf::from(ix.name(r))).collect();
        ix.scope == fingerprint
            && roots.len() == scope.roots.len()
            && scope.roots.iter().all(|r| roots.iter().any(|x| crate::fs::same_path_lexical(x, r)))
    });
    crate::win::background_io_priority();
    let had_snapshot = saved.is_some();
    if let Some(mut ix) = saved {
        if force_rescan {
            // Keep serving the saved index, but walk every root again.
            ix.marks.clear();
        }
        let n = ix.len();
        *live.write().unwrap() = ix;
        set_status(Phase::Scanning { root: String::new() }, n);
    } else {
        live.write().unwrap().scope = fingerprint;
    }

    // 2. Watch for changes from now on (applied after the catch-up, which may miss them).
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
            Err(e) => eprintln!("folio: can't watch {}: {e}", root.display()),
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

    // 3. Each root: catch up from the change journal, or walk it. The first walk goes
    //    straight into the live index (results appear as found); later ones into a fresh
    //    index that replaces the root's contents when done.
    for root_path in &scope.roots {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let root = live.write().unwrap().add_root(root_path);
        let saved_mark = live.read().unwrap().marks.iter().find(|m| m.root == root).copied();
        let now = volume::journal(root_path);
        if had_snapshot {
            if let Some(mark) = saved_mark {
                set_status(Phase::Scanning { root: String::new() }, live.read().unwrap().len());
                if let Some(next) = catch_up(&live, root, root_path, mark, &excludes, &stop) {
                    let mut ix = live.write().unwrap();
                    ix.marks.retain(|m| m.root != root);
                    ix.marks.push(Mark { next, ..mark });
                    continue;
                }
                if stop.load(Ordering::Relaxed) {
                    return;
                }
            }
        }
        set_status(Phase::Scanning { root: root_path.display().to_string() }, live.read().unwrap().len());
        progress.store(0, Ordering::Relaxed);
        let root_id = volume::file_id(root_path).unwrap_or(0);
        if had_snapshot {
            let fresh = RwLock::new(Index::default());
            let r = fresh.write().unwrap().add_root(root_path);
            fresh.write().unwrap().set_id(r, root_id, r);
            crawl(&fresh, r, r, root_path, &excludes, &stop, &progress);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let fresh = fresh.into_inner().unwrap();
            live.write().unwrap().replace_subtree(root, &fresh, r);
        } else {
            live.write().unwrap().set_id(root, root_id, root);
            crawl(&live, root, root, root_path, &excludes, &stop, &progress);
            if stop.load(Ordering::Relaxed) {
                return;
            }
        }
        let mut ix = live.write().unwrap();
        ix.set_id(root, root_id, root);
        ix.marks.retain(|m| m.root != root);
        // The position from before the walk: what changed during it is replayed next time.
        if let Some(j) = now {
            ix.marks.push(Mark { root, journal: j.id, next: j.next });
        }
    }
    drain(&mut pending, &mut rescan, Duration::ZERO);
    if !pending.is_empty() {
        reconcile(&live, &std::mem::take(&mut pending), &excludes, &stop);
    }
    let save = |ix: &Index| {
        if let Some(cache) = &store {
            if let Err(e) = cache.save(ix) {
                eprintln!("folio: couldn't save the search index: {e}");
            }
        }
    };
    let maybe_compact = |ix: &mut Index| {
        if ix.deleted > 50_000 && ix.deleted * 4 > ix.nodes.len() {
            ix.compact();
        }
    };
    {
        let mut ix = live.write().unwrap();
        maybe_compact(&mut ix);
    }
    {
        let ix = live.read().unwrap();
        save(&ix);
        set_status(Phase::Ready, ix.len());
    }

    // 4. Follow changes: batch them for a second, then reconcile the touched folders. The
    //    journal position saved with the index lags a cycle behind, so every change before it
    //    has certainly been applied. When idle, sample the journal every 45 s so marks stay
    //    fresh (avoiding journal wrap) without opening every drive handle every second.
    const IDLE_JOURNAL_POLL: Duration = Duration::from_secs(45);
    let mut dirty_since_save = false;
    let mut last_save = Instant::now();
    let mut last_journal_poll: Option<Instant> = None;
    let mut had_activity = false;
    let mut prev_marks = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let should_sample = had_activity || last_journal_poll.is_none_or(|t| t.elapsed() >= IDLE_JOURNAL_POLL);
        let marks_now = if should_sample {
            last_journal_poll = Some(Instant::now());
            had_activity = false;
            scope.roots.iter().filter_map(|p| volume::journal(p).map(|j| (p.as_path(), j))).collect()
        } else {
            Vec::new()
        };
        drain(&mut pending, &mut rescan, Duration::from_secs(1));
        if rescan {
            // The change buffer overflowed: some events were lost. The journal says which
            // folders changed; without one, every folder is checked.
            rescan = false;
            pending.clear();
            set_status(Phase::Scanning { root: String::new() }, live.read().unwrap().len());
            let committed = live.read().unwrap().marks.clone();
            for path in &scope.roots {
                let root = live.read().unwrap().root_of(path);
                let Some(root) = root else { continue };
                let caught = committed.iter().find(|m| m.root == root).and_then(|m| catch_up(&live, root, path, *m, &excludes, &stop));
                if caught.is_none() && !stop.load(Ordering::Relaxed) {
                    reconcile_subtree(&live, root, &excludes, &stop);
                }
            }
            set_status(Phase::Ready, live.read().unwrap().len());
            dirty_since_save = true;
            had_activity = true;
        }
        if !pending.is_empty() {
            reconcile(&live, &std::mem::take(&mut pending), &excludes, &stop);
            maybe_compact(&mut live.write().unwrap());
            generation.fetch_add(1, Ordering::Relaxed);
            changed();
            dirty_since_save = true;
            had_activity = true;
        }
        if !prev_marks.is_empty() {
            commit_journal_marks(&mut live.write().unwrap(), &prev_marks);
        }
        prev_marks = marks_now;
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

/// Reconciles every folder under one root.
fn reconcile_subtree(index: &RwLock<Index>, root: u32, excludes: &Excludes, stop: &AtomicBool) {
    let dirs: Vec<PathBuf> = {
        let ix = index.read().unwrap();
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            out.push(ix.path(d));
            stack.extend(ix.children(d).filter(|&c| {
                let n = ix.nodes[c as usize];
                n.is_dir() && n.flags & F_LINK == 0
            }));
        }
        out
    };
    for chunk in dirs.chunks(500) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        reconcile(index, &chunk.iter().cloned().collect(), excludes, stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    fn crawl_dir(root: &Path) -> RwLock<Index> {
        let index = RwLock::new(Index::default());
        let r = index.write().unwrap().add_root(root);
        crawl(&index, r, r, root, &Excludes::default(), &AtomicBool::new(false), &AtomicUsize::new(0));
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

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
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
        assert_eq!(ix.names.folded(ix.nodes[cafe as usize].name), Some("café.txt"));
    }

    #[test]
    fn names_are_stored_once() {
        let mut ix = Index::default();
        let r = ix.add_root(Path::new(r"C:\"));
        let a = ix.add(r, "a", F_DIR, 0);
        let b = ix.add(r, "b", F_DIR, 0);
        let x = ix.add(a, "index.js", 0, 0);
        let y = ix.add(b, "index.js", 0, 0);
        assert_eq!(ix.nodes[x as usize].name, ix.nodes[y as usize].name);
        assert_eq!(ix.names.len(), 4);
        assert_eq!(ix.children(r).collect::<Vec<_>>(), vec![a, b]);
        let nm = ix.names.intern("node_modules");
        assert_eq!(ix.names.noise(nm), 300);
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
        reconcile(&index, &changed, &Excludes::default(), &no_cancel());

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
    fn a_replaced_folder_loses_its_old_contents() {
        let t = TempDir::new("index-replace");
        std::fs::create_dir_all(t.0.as_path().join(r"d\sub")).unwrap();
        std::fs::write(t.0.as_path().join(r"d\sub\old.txt"), "x").unwrap();
        let index = crawl_dir(t.0.as_path());
        // Same name, different folder; only the top folder's change is seen.
        std::fs::remove_dir_all(t.0.as_path().join("d")).unwrap();
        std::fs::create_dir_all(t.0.as_path().join(r"d\sub")).unwrap();
        std::fs::write(t.0.as_path().join(r"d\sub\new.txt"), "x").unwrap();
        reconcile(&index, &[t.0.as_path().to_path_buf()].into_iter().collect(), &Excludes::default(), &no_cancel());
        let ix = index.read().unwrap();
        let all = names(&ix);
        if cfg!(windows) {
            assert!(all.iter().any(|p| p.ends_with(r"d\sub\new.txt")), "{all:?}");
            assert!(!all.iter().any(|p| p.ends_with("old.txt")), "{all:?}");
        }
    }

    #[test]
    fn queued_crawl_cannot_add_children_to_a_deleted_node() {
        let t = TempDir::new("index-deleted-crawl");
        let dir = t.0.join("folder");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("current.txt"), "x").unwrap();
        let index = RwLock::new(Index::default());
        let (root, stale) = {
            let mut ix = index.write().unwrap();
            let root = ix.add_root(&t.0);
            let stale = ix.add(root, "folder", F_DIR, 0);
            ix.delete(&[stale]);
            (root, stale)
        };
        let excludes = Excludes::default();
        let stop = no_cancel();
        crawl(&index, root, stale, &dir, &excludes, &stop, &AtomicUsize::new(0));
        assert!(names(&index.read().unwrap()).is_empty());

        reconcile(&index, &[t.0.clone(), dir.clone()].into_iter().collect(), &excludes, &stop);
        let ix = index.read().unwrap();
        let current = ix.lookup_dir(&dir).unwrap();
        assert_ne!(current, stale);
        assert_eq!(ix.children(current).map(|i| ix.name(i)).collect::<Vec<_>>(), ["current.txt"]);
        assert_eq!(names(&ix).len(), 2);
    }

    #[test]
    fn journal_samples_and_rescan_use_current_roots_after_compaction() {
        let t = TempDir::new("index-compact-roots");
        let first = t.0.join("first");
        let second = t.0.join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let mut ix = Index::default();
        let first_id = ix.add_root(&first);
        let removed = ix.add(first_id, "removed.txt", 0, 0);
        let old_second_id = ix.add_root(&second);
        ix.marks.push(Mark { root: old_second_id, journal: 20, next: 39 });

        // Samples can be in flight when compaction changes the second root's ID.
        let samples = [
            (first.as_path(), volume::Journal { id: 10, first: 0, next: 30 }),
            (second.as_path(), volume::Journal { id: 20, first: 0, next: 40 }),
        ];
        ix.delete(&[removed]);
        ix.compact();
        let second_id = ix.root_of(&second).unwrap();
        assert_ne!(second_id, old_second_id);
        assert_eq!(ix.marks, [Mark { root: second_id, journal: 20, next: 39 }]);
        commit_journal_marks(&mut ix, &samples);

        let file = t.0.join("index.bin");
        ix.save(&file).unwrap();
        let loaded = Index::load(&file).expect("marks refer to valid roots");
        let first_id = loaded.root_of(&first).unwrap();
        let second_id = loaded.root_of(&second).unwrap();
        assert_eq!(loaded.marks, [
            Mark { root: first_id, journal: 10, next: 30 },
            Mark { root: second_id, journal: 20, next: 40 },
        ]);
        let live = RwLock::new(loaded);
        std::fs::write(second.join("new.txt"), "x").unwrap();
        reconcile_subtree(&live, second_id, &Excludes::default(), &no_cancel());
        let ix = live.read().unwrap();
        assert_eq!(ix.children(first_id).count(), 0);
        assert_eq!(ix.children(second_id).map(|i| ix.name(i)).collect::<Vec<_>>(), ["new.txt"]);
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
            ix.scope = 42;
            ix.marks.push(Mark { root: 0, journal: 7, next: 99 });
            ix.save(&file).unwrap();
        }
        let loaded = Index::load(&file).expect("loads");
        assert_eq!(names(&loaded), names(&index.read().unwrap()));
        assert_eq!(loaded.deleted, 1);
        assert_eq!(loaded.scope, 42);
        assert_eq!(loaded.marks, vec![Mark { root: 0, journal: 7, next: 99 }]);
        let deep = loaded.lookup_dir(&t.0.as_path().join(r"src\deep")).unwrap();
        assert_eq!(loaded.children(deep).count(), 1);
        let mut compacted = loaded;
        compacted.compact();
        assert_eq!(compacted.deleted, 0);
        assert_eq!(names(&compacted), names(&index.read().unwrap()));
        assert!(compacted.lookup_dir(&t.0.as_path().join(r"src\deep")).is_some(), "folder lookup rebuilt");
        assert_eq!(compacted.marks.len(), 1);
        // Corrupt files are refused, not trusted.
        std::fs::write(&file, b"FRIX\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xff\xff\xff").unwrap();
        assert!(Index::load(&file).is_none());
    }

    #[test]
    fn superseded_cache_writer_cannot_publish_a_staged_snapshot() {
        let t = TempDir::new("index-cache-writer");
        let path = t.0.join("index.bin");
        let first = CacheWriter::claim(path.clone());
        let old_index = Index { scope: 1, ..Index::default() };
        first.save(&old_index).unwrap();

        let staged = t.0.join("retiring.tmp");
        old_index.write_snapshot(std::fs::File::create(&staged).unwrap()).unwrap();
        let second = CacheWriter::claim(path.clone());
        let current_index = Index { scope: 2, ..Index::default() };
        second.save(&current_index).unwrap();

        first.publish(&staged).unwrap();
        assert!(staged.exists(), "the old writer did not rename its staged file");
        first.save(&old_index).unwrap();
        assert_eq!(Index::load(&path).unwrap().scope, 2);
        std::fs::remove_file(&staged).unwrap();
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 1);
    }

    #[test]
    fn rejects_truncated_cache_sections_and_impossible_counts() {
        let t = TempDir::new("index-cache-counts");
        let path = t.0.join("index.bin");
        let mut valid = Vec::from(*Index::MAGIC);
        valid.extend(Index::VERSION.to_le_bytes());
        valid.extend(0u64.to_le_bytes());
        // An empty cache has a zero count in all four sections.
        valid.extend([0u8; 16]);
        std::fs::write(&path, &valid).unwrap();
        assert!(Index::load(&path).is_some());
        for offset in [16, 20, 24, 28] {
            let mut corrupt = valid.clone();
            corrupt[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            std::fs::write(&path, corrupt).unwrap();
            assert!(Index::load(&path).is_none(), "accepted impossible count at {offset}");
        }

        let mut truncated_name = valid.clone();
        truncated_name[16..20].copy_from_slice(&1u32.to_le_bytes());
        truncated_name.splice(20..20, u16::MAX.to_le_bytes());
        std::fs::write(&path, truncated_name).unwrap();
        assert!(Index::load(&path).is_none(), "accepted a truncated name");
    }

    #[test]
    fn catches_up_from_the_change_journal() {
        let t = TempDir::new("index-journal");
        std::fs::create_dir_all(t.0.as_path().join("a").join("b")).unwrap();
        std::fs::write(t.0.as_path().join(r"a\b\keep.txt"), "x").unwrap();
        std::fs::write(t.0.as_path().join("gone.txt"), "x").unwrap();
        let Some(j) = volume::journal(t.0.as_path()) else {
            eprintln!("no change journal on this volume; skipped");
            return;
        };
        let index = RwLock::new(Index::default());
        let r = index.write().unwrap().add_root(t.0.as_path());
        index.write().unwrap().set_id(r, volume::file_id(t.0.as_path()).unwrap(), r);
        crawl(&index, r, r, t.0.as_path(), &Excludes::default(), &no_cancel(), &AtomicUsize::new(0));
        let mark = Mark { root: r, journal: j.id, next: j.next };
        // Changes while "not running": deep, shallow, and a new folder tree.
        std::fs::write(t.0.as_path().join(r"a\b\new.txt"), "x").unwrap();
        std::fs::remove_file(t.0.as_path().join("gone.txt")).unwrap();
        std::fs::create_dir_all(t.0.as_path().join(r"c\d")).unwrap();
        std::fs::write(t.0.as_path().join(r"c\d\deep.txt"), "x").unwrap();
        let next = catch_up(&index, r, t.0.as_path(), mark, &Excludes::default(), &no_cancel()).expect("journal readable");
        assert!(next >= j.next);
        let root = t.0.as_path().to_string_lossy().into_owned();
        assert_eq!(
            names(&index.read().unwrap()),
            [r"a", r"a\b", r"a\b\keep.txt", r"a\b\new.txt", r"c", r"c\d", r"c\d\deep.txt"]
                .iter()
                .map(|s| format!(r"{root}\{s}"))
                .collect::<Vec<_>>()
        );
        // A position from another journal can't be used.
        assert!(catch_up(&index, r, t.0.as_path(), Mark { journal: j.id ^ 1, ..mark }, &Excludes::default(), &no_cancel()).is_none());
    }

    #[test]
    fn service_rebuilds_corrupt_cache_then_catches_up_on_the_next_start() {
        let t = TempDir::new("index-service");
        let data = t.0.as_path().join("data");
        std::fs::create_dir_all(data.join("docs")).unwrap();
        std::fs::write(data.join(r"docs\first.txt"), "x").unwrap();
        let store = t.0.as_path().join("index.bin");
        std::fs::write(&store, b"truncated index").unwrap();
        let scope = Scope { roots: vec![data.clone()], excludes: vec![], exclude_exts: vec![], exclude_names: vec![] };
        let wait_ready = |svc: &IndexService| {
            let until = Instant::now() + Duration::from_secs(20);
            while svc.status().phase != Phase::Ready {
                assert!(Instant::now() < until, "index never became ready");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let first_scope = scope.clone();
        let svc = IndexService::start(move || first_scope, Some(store.clone()), false, || {});
        wait_ready(&svc);
        svc.stop();
        let rebuilt = Index::load(&store).expect("the damaged cache was replaced");
        assert!(names(&rebuilt).iter().any(|p| p.ends_with("first.txt")));
        std::thread::sleep(Duration::from_millis(1500));

        std::fs::write(data.join(r"docs\second.txt"), "x").unwrap();
        let svc = IndexService::start(move || scope, Some(store.clone()), false, || {});
        wait_ready(&svc);
        let has = |name: &str| {
            let ix = svc.index.read().unwrap();
            (0..ix.nodes.len() as u32).any(|i| !ix.nodes[i as usize].is_deleted() && ix.name(i) == name)
        };
        assert!(has("first.txt") && has("second.txt"));
        if volume::journal(&data).is_some() {
            assert!(!svc.index.read().unwrap().marks.is_empty(), "journal position kept");
        }
        svc.stop();
        std::thread::sleep(Duration::from_millis(1500));
    }

    #[test]
    fn replace_subtree_swaps_contents() {
        let mut live = Index::default();
        let r = live.add_root(Path::new(r"C:\"));
        let a = live.add(r, "old", F_DIR, 0);
        live.add(a, "x.txt", 0, 0);
        let mut fresh = Index::default();
        let fr = fresh.add_root(Path::new(r"C:\"));
        let b = fresh.add(fr, "new", F_DIR, 0);
        fresh.add(b, "y.txt", 0, 0);
        live.replace_subtree(r, &fresh, fr);
        assert_eq!(names(&live), vec![r"C:\new".to_string(), r"C:\new\y.txt".to_string()]);
        assert!(live.lookup_dir(Path::new(r"C:\new")).is_some());
        assert!(live.lookup_dir(Path::new(r"C:\old")).is_none());
    }

    #[test]
    fn excludes_files_by_extension() {
        let e = Excludes::new(&[]).with_extensions(&["pek".into(), "tar.gz".into()]);
        assert!(e.excluded_file("Voice.PEK"));
        assert!(e.excluded_file("a.tar.gz"));
        assert!(!e.excluded_file("a.gz"));
        assert!(!e.excluded_file("speak"));
        assert!(!e.excluded_file(".pek"));
        assert!(!Excludes::new(&[]).excluded_file("a.pek"));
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

    #[test]
    fn excludes_folders_by_name_anywhere() {
        let e = Excludes::new(&[]).with_names(&["node_modules".into(), "Build Output".into()]);
        assert!(e.excluded(Path::new(r"D:\Projects\app\node_modules")));
        assert!(e.excluded(Path::new(r"D:\Projects\app\NODE_MODULES\react\index.js")));
        assert!(e.excluded(Path::new(r"C:\x\y\build output\z")));
        assert!(e.excluded(Path::new(r"\\server\share\node_modules")));
        assert!(!e.excluded(Path::new(r"D:\Projects\app\node_modules2")));
        assert!(!e.excluded(Path::new(r"D:\Projects\my_node_modules\x")));
        assert!(!e.excluded(Path::new(r"\\node_modules\share")));
        assert!(!Excludes::new(&[]).excluded(Path::new(r"D:\a\node_modules")));
    }

    #[test]
    fn explains_why_a_path_is_not_indexed() {
        let e = Excludes::new(&[PathBuf::from(r"D:\Games\Cache")])
            .with_names(&["Node_Modules".into()])
            .with_extensions(&["pek".into()]);
        let r = |p: &str, dir: bool| e.reason(Path::new(p), dir);
        assert_eq!(r(r"d:\games\cache\x", true), Some(NotIndexed::Folder(PathBuf::from(r"D:\Games\Cache"))));
        assert_eq!(r(r"D:\app\node_modules\react", true), Some(NotIndexed::Name("Node_Modules".into())));
        assert_eq!(r(r"C:\Windows\WinSxS\amd64", true), Some(NotIndexed::System(r"Windows\WinSxS")));
        assert_eq!(r(r"D:\voice\a.PEK", false), Some(NotIndexed::FileType(".pek".into())));
        // Name rules are for folders: a file called like one is still indexed.
        assert_eq!(r(r"D:\app\node_modules", false), None);
        assert_eq!(r(r"D:\app\src", true), None);
        assert_eq!(r(r"D:\app\a.pek", true), None);
    }

    #[test]
    fn not_indexed_checks_the_indexed_drives() {
        let mut p = crate::prefs::Prefs::default();
        let fixed = |root: &Path| root == Path::new(r"C:\");
        assert_eq!(not_indexed(&p, Path::new(r"C:\Users"), true, fixed), None);
        assert_eq!(not_indexed(&p, Path::new(r"E:\Photos"), true, fixed), Some(NotIndexed::OutsideRoots));
        assert_eq!(not_indexed(&p, Path::new(r"\\server\share\x"), true, fixed), Some(NotIndexed::OutsideRoots));
        p.index_drives = Some(vec![PathBuf::from(r"E:\")]);
        assert_eq!(not_indexed(&p, Path::new(r"E:\Photos"), true, fixed), None);
        assert_eq!(not_indexed(&p, Path::new(r"C:\Users"), true, fixed), Some(NotIndexed::OutsideRoots));
        p.index_exclude_names = vec!["Photos".into()];
        assert_eq!(not_indexed(&p, Path::new(r"E:\Photos\2026"), true, fixed), Some(NotIndexed::Name("Photos".into())));
    }

    #[test]
    fn scope_fingerprint_tracks_exclusions() {
        let a = Scope { roots: vec![PathBuf::from(r"C:\")], excludes: vec![], exclude_exts: vec![], exclude_names: vec![] };
        let b = Scope { roots: vec![PathBuf::from(r"c:\")], excludes: vec![], exclude_exts: vec![], exclude_names: vec![] };
        let c = Scope { roots: vec![PathBuf::from(r"C:\")], excludes: vec![PathBuf::from(r"C:\x")], exclude_exts: vec![], exclude_names: vec![] };
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_ne!(a.fingerprint(), c.fingerprint());
    }
}
