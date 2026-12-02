//! Matching and ranking for the search palette: apps first (strong matches only), then
//! files and folders from the index.
//!
//! Matching is case-insensitive: exact name, then name without extension, prefix, start of a
//! word inside the name (`rep` finds `my-report.pdf`, `Report` in `AnnualReport`), anywhere
//! in the name, and finally (only when little else matched) fuzzy in-order letters. A word
//! with `\` also constrains the folders above the item (`proj\readme`). The filter box's
//! terms work too: `ext:pdf,docx`, `type:folder`, `size:>10mb`, `modified:week`, `*`/`?`.
//!
//! Ranking then favours things opened from the palette before, items in the user's profile,
//! recently modified and shallower items, and pushes down caches, dependencies and system
//! folders.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::apps::{self, App};
use crate::fs::{self, Visibility};
use crate::index::{F_DIR, F_HIDDEN, F_NON_ASCII, F_SYSTEM, Index, NO_PARENT};

/// Results shown at most.
pub const MAX_FILES: usize = 60;
pub const MAX_APPS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitKind {
    App(App),
    File { is_dir: bool },
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub kind: HitKind,
    pub name: String,
    /// The file or folder; for apps, the program when known.
    pub path: Option<PathBuf>,
    /// Second line: the containing folder, or "App".
    pub detail: String,
    /// Byte ranges of `name` that matched (for highlighting).
    pub highlight: Vec<Range<usize>>,
    pub score: i32,
}

impl Hit {
    /// Key for launch counts / recent items.
    pub fn key(&self) -> String {
        match &self.kind {
            HitKind::App(a) => a.key(),
            HitKind::File { .. } => file_key(self.path.as_deref().unwrap_or(Path::new(""))),
        }
    }
}

pub fn file_key(p: &Path) -> String {
    format!("file:{}", p.to_string_lossy().to_lowercase())
}

// ---- matching -------------------------------------------------------------------------

/// One search word: the part matched against names, plus folder constraints from `a\b`.
#[derive(Clone, Debug, PartialEq)]
struct Word {
    text: String,
    wildcard: bool,
    /// Lower-case names that must each appear (as a substring) in some folder above the
    /// item, outermost first.
    folders: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Plan {
    words: Vec<Word>,
    filter: fs::Query,
}

impl Plan {
    pub fn parse(text: &str) -> Plan {
        let filter = fs::Query::parse(text);
        let words = filter
            .words()
            .iter()
            .filter_map(|w| {
                let mut parts: Vec<String> = w.split(['\\', '/']).filter(|p| !p.is_empty()).map(str::to_string).collect();
                let text = parts.pop()?;
                Some(Word { wildcard: text.contains(['*', '?']), text, folders: parts })
            })
            .collect();
        Plan { words, filter }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.filter.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Strength {
    Fuzzy,
    Substring,
    WordStart,
    Initials,
    Prefix,
    Stem,
    Exact,
}

impl Strength {
    fn score(self) -> i32 {
        match self {
            Strength::Exact => 1000,
            Strength::Stem => 950,
            Strength::Prefix => 800,
            Strength::Initials => 700,
            Strength::WordStart => 650,
            Strength::Substring => 450,
            Strength::Fuzzy => 150,
        }
    }
}

fn is_boundary(name: &[u8], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let (prev, cur) = (name[i - 1], name[i]);
    matches!(prev, b' ' | b'-' | b'_' | b'.' | b'(' | b'[' | b'+' | b',')
        || (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
        || (prev.is_ascii_alphabetic() && cur.is_ascii_digit())
}

/// Case-insensitive ASCII search of `needle` (already lower-case) from `from`.
fn find_ci(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    (from..=hay.len() - needle.len())
        .find(|&i| hay[i].to_ascii_lowercase() == first && hay[i..i + needle.len()].iter().zip(needle).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// In-order letters with bonuses for word starts and runs; `None` if not all present.
/// Prefers letters that continue a run or start a word ("vsc" → **V**isual **S**tudio
/// **C**ode), falling back to the first occurrence of each letter.
fn fuzzy(name: &str, word: &str) -> Option<(i32, Vec<Range<usize>>)> {
    // Cheap rejection first: most names don't contain the letters in order at all.
    if name.is_ascii() && word.is_ascii() {
        let mut want = word.bytes().peekable();
        for b in name.bytes() {
            if want.peek().is_some_and(|w| *w == b.to_ascii_lowercase()) {
                want.next();
            }
        }
        if want.peek().is_some() {
            return None;
        }
    }
    fuzzy_with(name, word, true).or_else(|| fuzzy_with(name, word, false))
}

fn fuzzy_with(name: &str, word: &str, boundaries_only: bool) -> Option<(i32, Vec<Range<usize>>)> {
    let lower: Vec<(usize, char)> = name.char_indices().flat_map(|(i, c)| c.to_lowercase().map(move |l| (i, l))).collect();
    let bytes = name.as_bytes();
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut score = 0;
    let mut pos = 0;
    let mut last: Option<usize> = None;
    for wc in word.chars() {
        let (k, &(i, _)) = lower.iter().enumerate().skip(pos).find(|&(k, &(i, c))| {
            c == wc && (!boundaries_only || last.is_some_and(|l| l + 1 == k) || is_boundary(bytes, i))
        })?;
        if last.is_some_and(|l| l + 1 == k) {
            score += 8;
        } else if last.is_some() {
            score -= 3;
        }
        if is_boundary(bytes, i) {
            score += 10;
        }
        let end = i + name[i..].chars().next().map_or(1, char::len_utf8);
        match ranges.last_mut() {
            Some(r) if r.end == i => r.end = end,
            _ => ranges.push(i..end),
        }
        last = Some(k);
        pos = k + 1;
    }
    Some((score, ranges))
}

/// How well one word matches a name.
fn match_word(name: &str, ascii: bool, word: &Word, allow_fuzzy: bool, initials: Option<&str>) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let w = word.text.as_str();
    if word.wildcard {
        return fs::name_matches(name, w).then(|| (Strength::Substring, 0, Vec::new()));
    }
    let owned;
    let (hay, needle): (&[u8], &[u8]) = if ascii {
        (name.as_bytes(), w.as_bytes())
    } else {
        // Lower-casing may change byte offsets; highlight on the lower-cased text only when
        // the lengths agree.
        owned = name.to_lowercase();
        (owned.as_bytes(), w.as_bytes())
    };
    let offsets_ok = hay.len() == name.len();
    let range = |i: usize| if offsets_ok { vec![i..i + needle.len()] } else { Vec::new() };
    if let Some(first) = find_ci(hay, needle, 0) {
        if hay.len() == needle.len() {
            return Some((Strength::Exact, 0, range(0)));
        }
        let stem_len = hay.iter().rposition(|&b| b == b'.').filter(|&d| d > 0).unwrap_or(hay.len());
        if first == 0 && needle.len() == stem_len {
            return Some((Strength::Stem, 0, range(0)));
        }
        if first == 0 {
            return Some((Strength::Prefix, 0, range(0)));
        }
        // Prefer an occurrence at a word start.
        let mut at = Some(first);
        while let Some(i) = at {
            if is_boundary(name.as_bytes(), i.min(name.len().saturating_sub(1))) && offsets_ok {
                return Some((Strength::WordStart, 0, range(i)));
            }
            at = find_ci(hay, needle, i + 1);
        }
        // Earlier is better.
        return Some((Strength::Substring, -(first.min(40) as i32), range(first)));
    }
    if let Some(ini) = initials {
        if needle.len() >= 2 && ini.starts_with(w) {
            return Some((Strength::Initials, 0, Vec::new()));
        }
    }
    if allow_fuzzy && needle.len() >= 2 {
        let (bonus, ranges) = fuzzy(name, w)?;
        return Some((Strength::Fuzzy, bonus, ranges));
    }
    None
}

/// Every word must match; returns the weakest strength, total score and highlights.
fn match_all(name: &str, ascii: bool, words: &[Word], allow_fuzzy: bool, initials: Option<&str>) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let mut weakest = Strength::Exact;
    let mut score = 0;
    let mut ranges = Vec::new();
    for w in words {
        let (s, bonus, r) = match_word(name, ascii, w, allow_fuzzy, initials)?;
        weakest = weakest.min(s);
        score += s.score() + bonus;
        ranges.extend(r);
    }
    if words.len() > 1 {
        score /= words.len() as i32;
    }
    ranges.sort_by_key(|r| r.start);
    Some((weakest, score, ranges))
}

// ---- apps -----------------------------------------------------------------------------

/// Apps whose names match well (fuzzy matches are kept but sorted to the end by the caller).
pub fn search_apps(list: &[App], plan: &Plan, counts: &HashMap<String, u32>) -> Vec<Hit> {
    // Apps only answer plain name searches.
    if plan.words.is_empty() || plan.words.iter().any(|w| w.wildcard || !w.folders.is_empty()) || !plan.filter.exts().is_empty() || plan.filter.kind().is_some() {
        return Vec::new();
    }
    let mut hits: Vec<Hit> = list
        .iter()
        .filter_map(|a| {
            let ini = apps::initials(&a.name);
            let (strength, mut score, highlight) = match_all(&a.name, a.name.is_ascii(), &plan.words, true, Some(&ini))?;
            score += counts.get(&a.key()).map_or(0, |&n| (n as i32 * 60).min(500));
            score -= a.name.len() as i32 / 3;
            if strength == Strength::Fuzzy {
                score -= 1000;
            }
            Some(Hit { kind: HitKind::App(a.clone()), name: a.name.clone(), path: a.target.clone(), detail: "App".into(), highlight, score })
        })
        .collect();
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    hits
}

// ---- files ----------------------------------------------------------------------------

/// What ranking needs to know about the user.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub visibility: Visibility,
    pub home: Option<PathBuf>,
    pub counts: HashMap<String, u32>,
}

/// Folder names whose contents are rarely what someone is looking for.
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

fn attrs_of(flags: u16) -> u32 {
    let mut a = 0;
    if flags & F_HIDDEN != 0 {
        a |= fs::ATTR_HIDDEN;
    }
    if flags & F_SYSTEM != 0 {
        a |= fs::ATTR_SYSTEM;
    }
    a
}

fn ext_ok(name: &str, exts: &[String]) -> bool {
    exts.is_empty()
        || name.rsplit_once('.').is_some_and(|(stem, e)| !stem.is_empty() && exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Ancestor folders (nearest first) of node `i`.
fn ancestors(ix: &Index, i: u32) -> impl Iterator<Item = u32> + '_ {
    let mut cur = ix.nodes[i as usize].parent;
    std::iter::from_fn(move || {
        if cur == NO_PARENT {
            return None;
        }
        let r = cur;
        cur = ix.nodes[cur as usize].parent;
        Some(r)
    })
}

/// `a\b\name`: each folder word must match an ancestor, in order from the outside in.
fn folders_ok(ix: &Index, i: u32, words: &[Word]) -> bool {
    words.iter().all(|w| {
        if w.folders.is_empty() {
            return true;
        }
        let chain: Vec<u32> = ancestors(ix, i).collect();
        let mut need = w.folders.iter().rev().peekable();
        for &a in &chain {
            let Some(f) = need.peek() else { break };
            if ix.name(a).to_lowercase().contains(f.as_str()) {
                need.next();
            }
        }
        need.peek().is_none()
    })
}

/// Score adjustments from where an item is and how it's used.
fn rank_bonus(ix: &Index, i: u32, home: Option<u32>, now: u32) -> i32 {
    let n = ix.nodes[i as usize];
    let mut bonus = 0;
    let mut depth = 0;
    let mut in_home = false;
    for a in ancestors(ix, i) {
        depth += 1;
        if Some(a) == home {
            in_home = true;
        }
        let name = ix.name(a);
        if let Some((_, p)) = NOISY.iter().find(|(k, _)| name.eq_ignore_ascii_case(k)) {
            bonus -= p;
        } else if name.starts_with('.') {
            // Tool and config folders (.vscode, .cargo, …).
            bonus -= 120;
        }
    }
    if in_home {
        bonus += 120;
    }
    bonus -= depth * 6;
    if n.flags & F_DIR != 0 {
        bonus += 25;
    }
    if n.flags & (F_HIDDEN | F_SYSTEM) != 0 {
        bonus -= 80;
    }
    if n.mtime > 0 {
        let age = now.saturating_sub(n.mtime);
        bonus += match age {
            a if a < 86_400 => 90,
            a if a < 7 * 86_400 => 60,
            a if a < 30 * 86_400 => 30,
            _ => 0,
        };
    }
    bonus -= ix.name(i).len() as i32 / 4;
    bonus
}

/// Searches the index. `cancelled` is polled so a newer keystroke can abandon this search.
pub fn search_index(ix: &Index, plan: &Plan, ctx: &Context, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<Hit>> {
    if plan.is_empty() {
        return Some(Vec::new());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0);
    let home = ctx.home.as_deref().and_then(|h| ix.lookup_dir(h));
    let want_dirs = plan.filter.kind();
    let exts = plan.filter.exts();
    // The cheap per-node test (name and attributes); folder words and metadata come later.
    let candidate = |i: usize, fuzzy: bool| -> Option<(i32, Strength)> {
        let n = &ix.nodes[i];
        if n.is_deleted() || n.parent == NO_PARENT {
            return None;
        }
        let is_dir = n.flags & F_DIR != 0;
        if want_dirs.is_some_and(|d| d != is_dir) || (!exts.is_empty() && is_dir) {
            return None;
        }
        if n.flags & (F_HIDDEN | F_SYSTEM) != 0 && !ctx.visibility.allows(attrs_of(n.flags)) {
            return None;
        }
        let name = ix.name(i as u32);
        if !ext_ok(name, exts) {
            return None;
        }
        if plan.words.is_empty() {
            return Some((0, Strength::Exact));
        }
        let (s, score, _) = match_all(name, n.flags & F_NON_ASCII == 0, &plan.words, fuzzy, None)?;
        Some((score, s))
    };
    // Keep the best few thousand by match score, scanning in parallel.
    const KEEP: usize = 3000;
    let scan = |fuzzy: bool| -> Option<Vec<(i32, u32)>> {
        let total = ix.nodes.len();
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
        let chunk = total.div_ceil(threads).max(1);
        let parts: Vec<Option<Vec<(i32, u32)>>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let candidate = &candidate;
                    s.spawn(move || {
                        let mut heap: BinaryHeap<Reverse<(i32, u32)>> = BinaryHeap::new();
                        let end = ((t + 1) * chunk).min(total);
                        for i in t * chunk..end {
                            if i % 65_536 == 0 && cancelled() {
                                return None;
                            }
                            if let Some((score, s)) = candidate(i, fuzzy) {
                                if fuzzy && s != Strength::Fuzzy {
                                    continue; // already found by the first pass
                                }
                                let key = (score + ix.nodes[i].mtime as i32 / 1_000_000_000, i as u32);
                                if heap.len() < KEEP {
                                    heap.push(Reverse(key));
                                } else if heap.peek().is_some_and(|Reverse(min)| key > *min) {
                                    heap.pop();
                                    heap.push(Reverse(key));
                                }
                            }
                        }
                        Some(heap.into_iter().map(|Reverse(k)| k).collect())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or(None)).collect()
        });
        let mut all = Vec::new();
        for p in parts {
            all.extend(p?);
        }
        Some(all)
    };
    let mut found = scan(false)?;
    if found.len() < MAX_FILES && plan.words.iter().any(|w| !w.wildcard && w.text.chars().count() >= 3) {
        found.extend(scan(true)?);
    }
    // Full ranking for the candidates.
    let mut hits: Vec<(i32, u32)> = found
        .into_iter()
        .filter(|&(_, i)| folders_ok(ix, i, &plan.words))
        .filter(|&(_, i)| {
            let m = ix.nodes[i as usize].mtime;
            plan.filter.modified_ok((m > 0).then(|| UNIX_EPOCH + Duration::from_secs(m as u64)))
        })
        .map(|(score, i)| {
            let mut s = score + rank_bonus(ix, i, home, now);
            if !ctx.counts.is_empty() {
                if let Some(&c) = ctx.counts.get(&file_key(&ix.path(i))) {
                    s += (c as i32 * 80).min(600);
                }
            }
            (s, i)
        })
        .collect();
    if cancelled() {
        return None;
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| ix.name(a.1).cmp(ix.name(b.1))));
    let mut out = Vec::new();
    for (score, i) in hits {
        if out.len() >= MAX_FILES {
            break;
        }
        let n = ix.nodes[i as usize];
        let path = ix.path(i);
        if plan.filter.has_size() {
            // Sizes aren't indexed: check the few items that would be shown.
            let size = std::fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
            if n.flags & F_DIR != 0 || !plan.filter.size_ok(size) {
                continue;
            }
        }
        let name = ix.name(i).to_string();
        let highlight = if plan.words.is_empty() {
            Vec::new()
        } else {
            match_all(&name, n.flags & F_NON_ASCII == 0, &plan.words, true, None).map(|m| m.2).unwrap_or_default()
        };
        out.push(Hit {
            kind: HitKind::File { is_dir: n.flags & F_DIR != 0 },
            detail: ix.parent_path(i).display().to_string(),
            name,
            path: Some(path),
            highlight,
            score,
        });
    }
    Some(out)
}

// ---- the search worker ------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct Results {
    pub query: String,
    pub apps: Vec<Hit>,
    pub files: Vec<Hit>,
    /// Weak (fuzzy) app matches, listed after the files.
    pub more_apps: Vec<Hit>,
}

/// Runs searches off the UI thread; a newer query cancels the one in progress.
pub struct Searcher {
    latest: Arc<AtomicU64>,
    tx: std::sync::mpsc::Sender<(u64, String, Context)>,
}

impl Searcher {
    pub fn new(
        index: Arc<RwLock<Index>>,
        apps: Arc<Mutex<Vec<App>>>,
        done: impl Fn(Results) + Send + 'static,
    ) -> Searcher {
        let latest = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<(u64, String, Context)>();
        let current = latest.clone();
        std::thread::Builder::new()
            .name("ferrule-search".into())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    // Skip to the newest queued query.
                    while let Ok(newer) = rx.try_recv() {
                        job = newer;
                    }
                    let (id, query, ctx) = job;
                    let cancelled = || current.load(Ordering::Relaxed) != id;
                    let plan = Plan::parse(&query);
                    let mut app_hits = search_apps(&apps.lock().unwrap(), &plan, &ctx.counts);
                    let split = app_hits.iter().position(|h| h.score < 0).unwrap_or(app_hits.len());
                    let mut more_apps = app_hits.split_off(split);
                    app_hits.truncate(MAX_APPS);
                    more_apps.truncate(MAX_APPS);
                    let files = {
                        let ix = index.read().unwrap();
                        search_index(&ix, &plan, &ctx, &cancelled)
                    };
                    let Some(files) = files else { continue };
                    if cancelled() {
                        continue;
                    }
                    done(Results { query, apps: app_hits, files, more_apps });
                }
            })
            .expect("spawn search thread");
        Searcher { latest, tx }
    }

    pub fn search(&self, query: String, ctx: Context) {
        let id = self.latest.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.tx.send((id, query, ctx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_of(paths: &[(&str, bool)]) -> Index {
        let mut ix = Index::default();
        let root = ix.add_root(Path::new(r"C:\"));
        for (p, dir) in paths {
            let mut parent = root;
            let parts: Vec<&str> = p.split('\\').collect();
            for (k, part) in parts.iter().enumerate() {
                let last = k + 1 == parts.len();
                let path = format!(r"C:\{}", parts[..=k].join("\\"));
                parent = match ix.lookup_dir(Path::new(&path)) {
                    Some(d) if !last || *dir => d,
                    _ => {
                        let is_dir = !last || *dir;
                        ix.add(parent, part, if is_dir { F_DIR } else { 0 } | if part.is_ascii() { 0 } else { F_NON_ASCII }, 0)
                    }
                };
            }
        }
        ix
    }

    fn names(ix: &Index, q: &str) -> Vec<String> {
        let ctx = Context { home: Some(PathBuf::from(r"C:\Users\me")), ..Default::default() };
        search_index(ix, &Plan::parse(q), &ctx, &|| false).unwrap().into_iter().map(|h| h.path.unwrap().display().to_string()).collect()
    }

    #[test]
    fn ranks_exact_prefix_wordstart_substring() {
        let ix = index_of(&[
            (r"Users\me\docs\xreport.txt", false),
            (r"Users\me\docs\annual-report.pdf", false),
            (r"Users\me\docs\report.pdf", false),
            (r"Users\me\docs\reports", true),
            (r"Users\me\docs\Report", false),
        ]);
        let r = names(&ix, "report");
        assert_eq!(r[0], r"C:\Users\me\docs\Report", "exact name first");
        assert_eq!(r[1], r"C:\Users\me\docs\report.pdf", "then name without extension");
        assert_eq!(r[2], r"C:\Users\me\docs\reports", "then prefix");
        assert_eq!(r[3], r"C:\Users\me\docs\annual-report.pdf", "then start of a word");
        assert_eq!(r[4], r"C:\Users\me\docs\xreport.txt", "then anywhere");
    }

    #[test]
    fn profile_beats_noise_folders() {
        let ix = index_of(&[(r"Users\me\AppData\Local\cache\notes.txt", false), (r"Users\me\notes.txt", false), (r"proj\node_modules\x\notes.txt", false)]);
        let r = names(&ix, "notes.txt");
        assert_eq!(r[0], r"C:\Users\me\notes.txt");
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn filters_and_folder_words() {
        let ix = index_of(&[(r"work\proj\README.md", false), (r"other\README.md", false), (r"work\proj\readme", true), (r"work\proj\notes.pdf", false)]);
        assert_eq!(names(&ix, r"proj\readme ext:md"), vec![r"C:\work\proj\README.md"]);
        assert_eq!(names(&ix, "readme type:folder"), vec![r"C:\work\proj\readme"]);
        assert_eq!(names(&ix, "ext:pdf"), vec![r"C:\work\proj\notes.pdf"]);
        assert_eq!(names(&ix, "*.md").len(), 2);
        assert!(names(&ix, "zzz").is_empty());
        // Fuzzy fills in when nothing matches directly.
        assert_eq!(names(&ix, "rdme ext:md").len(), 2);
    }

    #[test]
    fn non_ascii_names_match_case_insensitively() {
        let ix = index_of(&[(r"Users\me\Ériс.txt", false), (r"Users\me\Straße.doc", false)]);
        assert_eq!(names(&ix, "éri").len(), 1);
        assert_eq!(names(&ix, "STRASSE").len(), 0);
        assert_eq!(names(&ix, "straße").len(), 1);
    }

    #[test]
    fn hidden_items_follow_visibility() {
        let mut ix = index_of(&[(r"Users\me\secret.txt", false)]);
        let i = ix.nodes.iter().position(|n| n.parent != NO_PARENT && n.flags & F_DIR == 0).unwrap();
        ix.nodes[i].flags |= F_HIDDEN;
        assert!(names(&ix, "secret").is_empty());
        let ctx = Context { visibility: Visibility { hidden: true, protected: false }, ..Default::default() };
        assert_eq!(search_index(&ix, &Plan::parse("secret"), &ctx, &|| false).unwrap().len(), 1);
    }

    #[test]
    fn apps_match_prefix_words_initials_and_fuzzy() {
        let app = |n: &str| App { name: n.into(), id: n.into(), target: None };
        let list = vec![app("Visual Studio Code"), app("Calculator"), app("Steam"), app("Microsoft Teams")];
        let none = HashMap::new();
        let top = |q: &str| search_apps(&list, &Plan::parse(q), &none).into_iter().map(|h| (h.name, h.score >= 0)).collect::<Vec<_>>();
        assert_eq!(top("calc")[0], ("Calculator".into(), true));
        assert_eq!(top("vsc")[0], ("Visual Studio Code".into(), true), "initials");
        assert_eq!(top("code")[0], ("Visual Studio Code".into(), true), "word start");
        let teams = top("tms");
        assert_eq!(teams[0].0, "Microsoft Teams");
        assert!(!teams[0].1, "fuzzy-only matches are marked weak");
        let mut counts = HashMap::new();
        counts.insert(app("Microsoft Teams").key(), 5);
        let ranked: Vec<String> = search_apps(&list, &Plan::parse("te"), &counts).into_iter().map(|h| h.name).collect();
        assert_eq!(ranked[0], "Microsoft Teams", "often-launched apps rise");
    }

    #[test]
    fn highlights_matched_text() {
        let w = Plan::parse("rep").words;
        let (_, _, r) = match_all("my-report.pdf", true, &w, false, None).unwrap();
        assert_eq!(r, vec![3..6]);
        let (s, _, r) = match_all("Visual Studio Code", true, &Plan::parse("vsc").words, true, None).unwrap();
        assert_eq!(s, Strength::Fuzzy);
        assert_eq!(r, vec![0..1, 7..8, 14..15]);
    }
}

/// Manual benchmark: `cargo test --release bench_real_index -- --ignored --nocapture`.
/// Crawls C:\ (read-only) and times a few searches.
#[cfg(test)]
#[test]
#[ignore]
fn bench_real_index() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::Instant;
    let root = PathBuf::from(r"C:\");
    let index = RwLock::new(Index::default());
    let r = index.write().unwrap().add_root(&root);
    let t = Instant::now();
    crate::index::crawl(&index, r, &root, &crate::index::Excludes::new(&[]), &AtomicBool::new(false), &AtomicUsize::new(0));
    let ix = index.read().unwrap();
    println!("crawled {} entries in {:?}; names {} MB, nodes {} MB", ix.len(), t.elapsed(), ix.names.len() >> 20, (ix.nodes.len() * 16) >> 20);
    let ctx = Context { home: dirs::home_dir(), ..Default::default() };
    for q in ["a", "report", "notes ext:txt", "chrome", r"src\main.rs", "dwnld"] {
        let t = Instant::now();
        let hits = search_index(&ix, &Plan::parse(q), &ctx, &|| false).unwrap();
        println!("{q:>14}: {:>3} hits in {:>8.1?}  first: {:?}", hits.len(), t.elapsed(), hits.first().map(|h| h.path.clone()));
    }
    let file = std::env::temp_dir().join("ferrule-bench-index.bin");
    let t = Instant::now();
    ix.save(&file).unwrap();
    let saved = t.elapsed();
    let t = Instant::now();
    let loaded = Index::load(&file).unwrap();
    println!("save {saved:?}, load {:?}, file {} MB", t.elapsed(), std::fs::metadata(&file).unwrap().len() >> 20);
    assert_eq!(loaded.len(), ix.len());
    let _ = std::fs::remove_file(file);
}
