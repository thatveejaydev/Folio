//! Matching and ranking for the search palette: apps first (strong matches only), then
//! files and folders from the index.
//!
//! Matching is case-insensitive: exact name, then name without extension, prefix, start of a
//! word inside the name (`rep` finds `my-report.pdf`, `Report` in `AnnualReport`), anywhere
//! in the name, and finally (only when little else matched) fuzzy in-order letters. A word
//! with `\` also constrains the folders above the item (`proj\readme`). The filter box's
//! terms work too: `ext:pdf,docx`, `type:folder`, `size:>10mb`, `modified:week`, `*`/`?`.
//!
//! Each distinct name in the index is matched once per search; then every item carrying a
//! matching name is checked against the filters and fully ranked before the best are kept,
//! so filters and usage can't lose results to a cut-off.
//!
//! Ranking favours things opened from the palette before (recently and often, and most of
//! all for the same query), items in the user's profile, recently modified and shallower
//! items, and pushes down caches, dependencies and system folders.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::apps::{self, App};
use crate::fs::{self, Visibility};
use crate::index::{F_DIR, F_HIDDEN, F_SYSTEM, Index, NO_PARENT, Names, Node};
use crate::prefs::{LaunchStat, Pick};

/// Results shown at most.
pub const MAX_FILES: usize = 60;
pub const MAX_APPS: usize = 5;
/// Candidates kept for a `size:` search (sizes aren't indexed; they're checked afterwards).
const SIZE_CANDIDATES: usize = 3000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitKind {
    App(App),
    File { is_dir: bool },
    /// A Folio collection (opens a window showing it).
    Collection { id: u64, icon: &'static str, color: Option<u32> },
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
            HitKind::Collection { id, .. } => format!("collection:{id}"),
        }
    }
}

pub fn file_key(p: &Path) -> String {
    format!("file:{}", p.to_string_lossy().to_lowercase())
}

// ---- usage ----------------------------------------------------------------------------

/// Days for a launch's weight to halve.
const LAUNCH_HALF_DAYS: f64 = 30.0;
/// Days for a query → pick association's weight to halve.
const PICK_HALF_DAYS: f64 = 14.0;

/// What was opened from the palette, and for which queries.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub launches: HashMap<String, LaunchStat>,
    pub picks: Vec<Pick>,
}

/// The normalized form of a query for remembering picks.
pub fn pick_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn decay(count: u32, last: u64, now: u64, half_days: f64) -> f64 {
    let days = now.saturating_sub(last) as f64 / 86_400.0;
    count as f64 * 0.5f64.powf(days / half_days)
}

impl Usage {
    /// Ranking points per key for `query`: frequent and recent launches rise a little; items
    /// picked before for the same (or a similar) query rise a lot. One fresh pick for the
    /// exact query is worth more than the step from a word-start to a prefix match.
    pub fn points(&self, query: &str, now: u64) -> HashMap<String, i32> {
        let mut out: HashMap<String, i32> = HashMap::new();
        for (key, l) in &self.launches {
            let w = decay(l.count, l.last, now, LAUNCH_HALF_DAYS);
            let p = ((w.ln_1p() * 150.0) as i32).min(400);
            if p > 0 {
                out.insert(key.clone(), p);
            }
        }
        let q = pick_query(query);
        if !q.is_empty() {
            let mut weights: HashMap<&str, f64> = HashMap::new();
            for pick in &self.picks {
                let closeness = if pick.query == q {
                    1.0
                } else if pick.query.starts_with(&q) {
                    // Typed more last time: probably heading the same way.
                    0.6
                } else if q.starts_with(&pick.query) {
                    0.4
                } else {
                    continue;
                };
                *weights.entry(pick.key.as_str()).or_default() += closeness * decay(pick.count, pick.last, now, PICK_HALF_DAYS);
            }
            for (key, w) in weights {
                let p = ((w.ln_1p() * 400.0) as i32).min(600);
                *out.entry(key.to_string()).or_default() += p;
            }
        }
        out
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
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

    pub fn has_size(&self) -> bool {
        self.filter.has_size()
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

/// Fuzzy score for ASCII names and words, without allocating (same rules as [`fuzzy_with`]).
fn fuzzy_ascii(name: &[u8], word: &[u8], boundaries_only: bool) -> Option<i32> {
    let mut score = 0;
    let mut pos = 0;
    let mut last: Option<usize> = None;
    for &wc in word {
        let k = (pos..name.len())
            .find(|&k| name[k].to_ascii_lowercase() == wc && (!boundaries_only || last.is_some_and(|l| l + 1 == k) || is_boundary(name, k)))?;
        if last.is_some_and(|l| l + 1 == k) {
            score += 8;
        } else if last.is_some() {
            score -= 3;
        }
        if is_boundary(name, k) {
            score += 10;
        }
        last = Some(k);
        pos = k + 1;
    }
    Some(score)
}

/// In-order letters with bonuses for word starts and runs; `None` if not all present.
/// Prefers letters that continue a run or start a word ("vsc" → **V**isual **S**tudio
/// **C**ode), falling back to the first occurrence of each letter.
fn fuzzy(name: &str, word: &str, want_ranges: bool) -> Option<(i32, Vec<Range<usize>>)> {
    if name.is_ascii() && word.is_ascii() {
        // Cheap rejection first: most names don't contain the letters in order at all.
        let mut want = word.bytes().peekable();
        for b in name.bytes() {
            if want.peek().is_some_and(|w| *w == b.to_ascii_lowercase()) {
                want.next();
            }
        }
        if want.peek().is_some() {
            return None;
        }
        if !want_ranges {
            let (n, w) = (name.as_bytes(), word.as_bytes());
            return fuzzy_ascii(n, w, true).or_else(|| fuzzy_ascii(n, w, false)).map(|s| (s, Vec::new()));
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

/// How well one word matches a name. `folded` is the lower-case name for non-ASCII names.
/// Highlight ranges are only built when `want_ranges` is set (the final few results).
fn match_word(
    name: &str,
    folded: Option<&str>,
    word: &Word,
    allow_fuzzy: bool,
    initials: Option<&str>,
    want_ranges: bool,
) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let w = word.text.as_str();
    if word.wildcard {
        return fs::name_matches(name, w).then(|| (Strength::Substring, 0, Vec::new()));
    }
    // Lower-casing may change byte offsets; highlight on the lower-cased text only when the
    // lengths agree.
    let hay = folded.unwrap_or(name).as_bytes();
    let needle = w.as_bytes();
    let offsets_ok = hay.len() == name.len();
    let range = |i: usize| if offsets_ok && want_ranges { vec![i..i + needle.len()] } else { Vec::new() };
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
        let (bonus, ranges) = fuzzy(name, w, want_ranges)?;
        return Some((Strength::Fuzzy, bonus, ranges));
    }
    None
}

/// Every word must match; returns the weakest strength, total score and highlights.
fn match_all(
    name: &str,
    folded: Option<&str>,
    words: &[Word],
    allow_fuzzy: bool,
    initials: Option<&str>,
    want_ranges: bool,
) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let mut weakest = Strength::Exact;
    let mut score = 0;
    let mut ranges = Vec::new();
    for w in words {
        let (s, bonus, r) = match_word(name, folded, w, allow_fuzzy, initials, want_ranges)?;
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

/// `match_all` for a name that isn't in the index's name table.
fn match_text(name: &str, words: &[Word], allow_fuzzy: bool, initials: Option<&str>) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let low = (!name.is_ascii()).then(|| name.to_lowercase());
    match_all(name, low.as_deref(), words, allow_fuzzy, initials, true)
}

// ---- apps -----------------------------------------------------------------------------

/// Apps whose names match: strong matches, and weak (fuzzy-only) ones to list after files.
pub fn search_apps(list: &[App], plan: &Plan, points: &HashMap<String, i32>) -> (Vec<Hit>, Vec<Hit>) {
    // Apps only answer plain name searches.
    if plan.words.is_empty()
        || plan.words.iter().any(|w| w.wildcard || !w.folders.is_empty())
        || !plan.filter.exts().is_empty()
        || plan.filter.kind().is_some()
        || plan.filter.has_size()
    {
        return (Vec::new(), Vec::new());
    }
    let (mut strong, mut weak) = (Vec::new(), Vec::new());
    for a in list {
        let ini = apps::initials(&a.name);
        let Some((strength, mut score, highlight)) = match_text(&a.name, &plan.words, true, Some(&ini)) else { continue };
        score += points.get(&a.key()).copied().unwrap_or(0);
        score -= a.name.len() as i32 / 3;
        let hit = Hit { kind: HitKind::App(a.clone()), name: a.name.clone(), path: a.target.clone(), detail: "App".into(), highlight, score };
        if strength == Strength::Fuzzy { weak.push(hit) } else { strong.push(hit) }
    }
    for v in [&mut strong, &mut weak] {
        v.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    }
    (strong, weak)
}

// ---- collections -----------------------------------------------------------------------

/// A collection as Quickdraw sees it (a snapshot taken on the UI thread).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionInfo {
    pub id: u64,
    pub name: String,
    pub folders: usize,
    pub icon: &'static str,
    pub color: Option<u32>,
}

/// Collections whose names match a plain name search (no fuzzy matches: they'd be noise).
pub fn search_collections(list: &[CollectionInfo], plan: &Plan, points: &HashMap<String, i32>) -> Vec<Hit> {
    if plan.words.is_empty()
        || plan.words.iter().any(|w| w.wildcard || !w.folders.is_empty())
        || !plan.filter.exts().is_empty()
        || plan.filter.kind().is_some()
        || plan.filter.has_size()
    {
        return Vec::new();
    }
    let mut hits: Vec<Hit> = list
        .iter()
        .filter_map(|w| {
            let (strength, mut score, highlight) = match_text(&w.name, &plan.words, false, None)?;
            if strength == Strength::Fuzzy {
                return None;
            }
            let kind = HitKind::Collection { id: w.id, icon: w.icon, color: w.color };
            score += points.get(&format!("collection:{}", w.id)).copied().unwrap_or(0);
            let detail = format!("Collection · {} item{}", w.folders, if w.folders == 1 { "" } else { "s" });
            Some(Hit { kind, name: w.name.clone(), path: None, detail, highlight, score })
        })
        .collect();
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    hits.truncate(MAX_APPS);
    hits
}

// ---- files ----------------------------------------------------------------------------

/// What ranking needs to know about the user.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub visibility: Visibility,
    pub home: Option<PathBuf>,
    pub usage: Arc<Usage>,
    pub collections: Arc<Vec<CollectionInfo>>,
}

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

/// Whether name `id` contains `needle` (lower-case), ignoring case.
fn name_contains(names: &Names, id: u32, needle: &str) -> bool {
    find_ci(names.folded(id).unwrap_or(names.get(id)).as_bytes(), needle.as_bytes(), 0).is_some()
}

/// `a\b\name`: each folder word must match an ancestor, in order from the outside in.
fn folders_ok(ix: &Index, i: u32, words: &[Word]) -> bool {
    words.iter().all(|w| {
        let mut need = w.folders.iter().rev().peekable();
        if need.peek().is_none() {
            return true;
        }
        for a in ancestors(ix, i) {
            let Some(f) = need.peek() else { break };
            if name_contains(&ix.names, ix.nodes[a as usize].name, f) {
                need.next();
            }
        }
        need.peek().is_none()
    })
}

/// Score adjustments that depend only on the item itself.
fn local_bonus(ix: &Index, n: &Node, now: u32) -> i32 {
    let mut bonus = 0;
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
    bonus - ix.names.get(n.name).len() as i32 / 4
}

/// The most the folders above an item can add (being in the profile).
const MAX_PLACE_BONUS: i32 = 120;

/// Score adjustments from where an item is: depth, the user's profile, noisy folders.
fn place_bonus(ix: &Index, i: u32, home: Option<u32>) -> i32 {
    let mut bonus = 0;
    let mut depth = 0;
    let mut in_home = false;
    for a in ancestors(ix, i) {
        depth += 1;
        if Some(a) == home {
            in_home = true;
        }
        bonus -= ix.names.noise(ix.nodes[a as usize].name);
    }
    if in_home {
        bonus += MAX_PLACE_BONUS;
    }
    bonus - depth * 6
}

/// No match for this name.
const NO_MATCH: i32 = i32::MIN;

/// Runs `f` over `0..total` split across threads; `None` if any part was cancelled.
fn parallel<T: Send>(total: usize, f: impl Fn(Range<usize>) -> Option<T> + Sync) -> Option<Vec<T>> {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let threads = if total < 50_000 { 1 } else { threads };
    let chunk = total.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let f = &f;
                s.spawn(move || f(t * chunk..((t + 1) * chunk).min(total)))
            })
            .collect();
        handles.into_iter().map(|h| h.join().ok().flatten()).collect()
    })
}

/// Searches the index: the best results first (more than [`MAX_FILES`] for a `size:`
/// search, to be checked with [`filter_sizes`] outside the index lock). `cancelled` is polled
/// so a newer keystroke can abandon this search.
pub fn search_index(
    ix: &Index,
    plan: &Plan,
    ctx: &Context,
    points: &HashMap<String, i32>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<Hit>> {
    if plan.is_empty() {
        return Some(Vec::new());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0);
    let home = ctx.home.as_deref().and_then(|h| ix.lookup_dir(h));
    let want_dirs = plan.filter.kind();
    let exts = plan.filter.exts();
    let any_folders = plan.words.iter().any(|w| !w.folders.is_empty());
    let keep = if plan.has_size() { SIZE_CANDIDATES } else { MAX_FILES };

    // Files and folders opened before, by folder: (parent, lower-case name, points).
    let mut used: HashMap<u32, Vec<(String, i32)>> = HashMap::new();
    for (key, &p) in points {
        let Some(path) = key.strip_prefix("file:") else { continue };
        let path = Path::new(path);
        if let (Some(parent), Some(name)) = (path.parent().and_then(|d| ix.lookup_dir(d)), path.file_name()) {
            used.entry(parent).or_default().push((name.to_string_lossy().into_owned(), p));
        }
    }
    let usage_points = |n: &Node| -> i32 {
        let Some(list) = used.get(&n.parent) else { return 0 };
        let name = ix.names.folded(n.name).unwrap_or(ix.names.get(n.name));
        list.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or(0, |(_, p)| *p)
    };

    // 1. Score each distinct name once.
    let score_names = |fuzzy: bool, skip: Option<&[i32]>| -> Option<Vec<i32>> {
        let total = ix.names.len();
        let parts = parallel(total, |range| {
            let mut out = Vec::with_capacity(range.len());
            for id in range {
                if id % 65_536 == 0 && cancelled() {
                    return None;
                }
                let id32 = id as u32;
                let name = ix.names.get(id32);
                let score = if skip.is_some_and(|s| s[id] != NO_MATCH) || !ext_ok(name, exts) {
                    NO_MATCH
                } else if plan.words.is_empty() {
                    0
                } else {
                    match match_all(name, ix.names.folded(id32), &plan.words, fuzzy, None, false) {
                        Some((s, score, _)) if !fuzzy || s == Strength::Fuzzy => score,
                        _ => NO_MATCH,
                    }
                };
                out.push(score);
            }
            Some(out)
        })?;
        Some(parts.into_iter().flatten().collect())
    };

    // 2. Every item with a matching name: filters, full ranking, best `keep` per thread.
    let scan_nodes = |scores: &[i32]| -> Option<(usize, Vec<(i32, u32)>)> {
        let parts = parallel(ix.nodes.len(), |range| {
            let mut heap: BinaryHeap<Reverse<(i32, u32)>> = BinaryHeap::new();
            let mut eligible = 0usize;
            for i in range {
                if i % 65_536 == 0 && cancelled() {
                    return None;
                }
                let n = &ix.nodes[i];
                let s = scores[n.name as usize];
                if s == NO_MATCH || n.is_deleted() || n.parent == NO_PARENT {
                    continue;
                }
                let is_dir = n.flags & F_DIR != 0;
                if want_dirs.is_some_and(|d| d != is_dir) || (!exts.is_empty() && is_dir) {
                    continue;
                }
                if n.flags & (F_HIDDEN | F_SYSTEM) != 0 && !ctx.visibility.allows(attrs_of(n.flags)) {
                    continue;
                }
                if !plan.filter.modified_ok((n.mtime > 0).then(|| UNIX_EPOCH + Duration::from_secs(n.mtime as u64))) {
                    continue;
                }
                if any_folders && !folders_ok(ix, i as u32, &plan.words) {
                    continue;
                }
                eligible += 1;
                let local = s + local_bonus(ix, n, now) + usage_points(n);
                let full = heap.peek().map(|Reverse((min, _))| *min);
                if heap.len() >= keep && full.is_some_and(|min| local + MAX_PLACE_BONUS <= min) {
                    continue; // can't make the cut wherever it is
                }
                let key = (local + place_bonus(ix, i as u32, home), i as u32);
                if heap.len() < keep {
                    heap.push(Reverse(key));
                } else if heap.peek().is_some_and(|Reverse(min)| key > *min) {
                    heap.pop();
                    heap.push(Reverse(key));
                }
            }
            Some((eligible, heap.into_iter().map(|Reverse(k)| k).collect::<Vec<_>>()))
        })?;
        let mut eligible = 0;
        let mut all = Vec::new();
        for (e, v) in parts {
            eligible += e;
            all.extend(v);
        }
        Some((eligible, all))
    };

    let scores = score_names(false, None)?;
    let (eligible, mut found) = scan_nodes(&scores)?;
    if eligible < MAX_FILES && plan.words.iter().any(|w| !w.wildcard && w.text.chars().count() >= 3) {
        // Fuzzy fills in when little matched directly.
        let fuzzy = score_names(true, Some(&scores))?;
        found.extend(scan_nodes(&fuzzy)?.1);
    }
    if cancelled() {
        return None;
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| ix.name(a.1).cmp(ix.name(b.1))));
    found.truncate(keep);
    let hits = found
        .into_iter()
        .map(|(score, i)| {
            let n = ix.nodes[i as usize];
            let name = ix.name(i).to_string();
            let highlight = if plan.words.is_empty() {
                Vec::new()
            } else {
                match_all(&name, ix.names.folded(n.name), &plan.words, true, None, true).map(|m| m.2).unwrap_or_default()
            };
            Hit {
                kind: HitKind::File { is_dir: n.flags & F_DIR != 0 },
                detail: ix.parent_path(i).display().to_string(),
                name,
                path: Some(ix.path(i)),
                highlight,
                score,
            }
        })
        .collect();
    Some(hits)
}

/// Applies a `size:` term to ranked candidates (reads each file's size; call without holding
/// the index lock).
pub fn filter_sizes(hits: Vec<Hit>, plan: &Plan, cancelled: &dyn Fn() -> bool) -> Option<Vec<Hit>> {
    if !plan.has_size() {
        return Some(hits);
    }
    let mut out = Vec::new();
    for hit in hits {
        if out.len() >= MAX_FILES {
            break;
        }
        if cancelled() {
            return None;
        }
        if matches!(hit.kind, HitKind::File { is_dir: true }) {
            continue;
        }
        let size = hit.path.as_deref().and_then(|p| std::fs::symlink_metadata(p).ok()).map_or(0, |m| m.len());
        if plan.filter.size_ok(size) {
            out.push(hit);
        }
    }
    Some(out)
}

// ---- the search worker ------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct Results {
    pub query: String,
    /// Matching collections, listed first.
    pub collections: Vec<Hit>,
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
    pub fn new(index: Arc<RwLock<Index>>, apps: Arc<Mutex<Vec<App>>>, done: impl Fn(Results) + Send + 'static) -> Searcher {
        let latest = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<(u64, String, Context)>();
        let current = latest.clone();
        std::thread::Builder::new()
            .name("folio-search".into())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    // Skip to the newest queued query.
                    while let Ok(newer) = rx.try_recv() {
                        job = newer;
                    }
                    let (id, query, ctx) = job;
                    let cancelled = || current.load(Ordering::Relaxed) != id;
                    let plan = Plan::parse(&query);
                    let points = ctx.usage.points(&query, now_secs());
                    let collections = search_collections(&ctx.collections, &plan, &points);
                    let (mut app_hits, mut more_apps) = search_apps(&apps.lock().unwrap(), &plan, &points);
                    app_hits.truncate(MAX_APPS);
                    more_apps.truncate(MAX_APPS);
                    let files = {
                        let ix = index.read().unwrap();
                        search_index(&ix, &plan, &ctx, &points, &cancelled)
                    };
                    let Some(files) = files.and_then(|f| filter_sizes(f, &plan, &cancelled)) else { continue };
                    if cancelled() {
                        continue;
                    }
                    done(Results { query, collections, apps: app_hits, files, more_apps });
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
    use crate::index::F_NON_ASCII;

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

    fn ctx() -> Context {
        Context { home: Some(PathBuf::from(r"C:\Users\me")), ..Default::default() }
    }

    fn search(ix: &Index, q: &str, ctx: &Context) -> Vec<Hit> {
        let points = ctx.usage.points(q, now_secs());
        let plan = Plan::parse(q);
        let hits = search_index(ix, &plan, ctx, &points, &|| false).unwrap();
        filter_sizes(hits, &plan, &|| false).unwrap()
    }

    fn names(ix: &Index, q: &str) -> Vec<String> {
        search(ix, q, &ctx()).into_iter().map(|h| h.path.unwrap().display().to_string()).collect()
    }

    #[test]
    fn collections_match_by_name_only() {
        let list = vec![
            CollectionInfo { id: 1, name: "Client – Acme".into(), folders: 3, icon: "icons/layers.svg", color: None },
            CollectionInfo { id: 2, name: "Folio dev".into(), folders: 1, icon: "icons/code.svg", color: Some(0x3b82f6) },
        ];
        let find = |q: &str| search_collections(&list, &Plan::parse(q), &HashMap::new()).into_iter().map(|h| h.name).collect::<Vec<_>>();
        assert_eq!(find("acme"), vec!["Client – Acme"]);
        assert_eq!(find("fol"), vec!["Folio dev"]);
        assert!(find("ext:md").is_empty(), "filters are for files");
        assert!(find("xyz").is_empty());
        let hit = &search_collections(&list, &Plan::parse("folio"), &HashMap::new())[0];
        assert_eq!(hit.key(), "collection:2");
        assert_eq!(hit.detail, "Collection · 1 item");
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
    fn filters_apply_before_the_cut() {
        // Many better-named matches elsewhere must not hide the one inside `proj`.
        let mut paths: Vec<(String, bool)> = (0..200).map(|k| (format!(r"other{k}\main.rs"), false)).collect();
        paths.push((r"deep\a\b\c\d\proj\src\main_old.rs".into(), false));
        let refs: Vec<(&str, bool)> = paths.iter().map(|(p, d)| (p.as_str(), *d)).collect();
        let ix = index_of(&refs);
        assert_eq!(names(&ix, r"proj\main"), vec![r"C:\deep\a\b\c\d\proj\src\main_old.rs"]);
    }

    #[test]
    fn picks_for_a_query_rise_to_the_top() {
        let mut paths: Vec<(String, bool)> = (0..100).map(|k| (format!(r"Users\me\p{k}\budget.xlsx"), false)).collect();
        paths.push((r"x\y\z\old\budget-2019.xlsx".into(), false));
        let refs: Vec<(&str, bool)> = paths.iter().map(|(p, d)| (p.as_str(), *d)).collect();
        let ix = index_of(&refs);
        let target = r"C:\x\y\z\old\budget-2019.xlsx";
        let mut usage = Usage::default();
        usage.picks.push(Pick { query: "budget".into(), key: file_key(Path::new(target)), count: 2, last: now_secs() });
        let c = Context { usage: Arc::new(usage), ..ctx() };
        let r: Vec<String> = search(&ix, "budget", &c).into_iter().map(|h| h.path.unwrap().display().to_string()).collect();
        assert_eq!(r[0], target);
        // Other queries aren't affected much.
        let r: Vec<String> = search(&ix, "xlsx", &c).into_iter().map(|h| h.path.unwrap().display().to_string()).collect();
        assert_ne!(r[0], target);
    }

    #[test]
    fn usage_points_decay_and_follow_the_query() {
        let now = 1_000_000_000;
        let mut u = Usage::default();
        u.launches.insert("a".into(), LaunchStat { count: 5, last: now });
        u.launches.insert("b".into(), LaunchStat { count: 5, last: now - 365 * 86_400 });
        u.picks.push(Pick { query: "calc".into(), key: "c".into(), count: 1, last: now });
        let p = u.points("calc", now);
        assert!(p["a"] > p.get("b").copied().unwrap_or(0), "old launches fade");
        assert!(p["c"] > p["a"], "a pick for this query beats general use");
        let shorter = u.points("ca", now);
        assert!(shorter["c"] > 0 && shorter["c"] < p["c"], "a similar query counts, less");
        assert!(!u.points("notes", now).contains_key("c"));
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
        let c = Context { visibility: Visibility { hidden: true, protected: false }, ..Default::default() };
        assert_eq!(search(&ix, "secret", &c).len(), 1);
    }

    #[test]
    fn apps_match_prefix_words_initials_and_fuzzy() {
        let app = |n: &str| App { name: n.into(), id: n.into(), target: None };
        let list = vec![app("Visual Studio Code"), app("Calculator"), app("Steam"), app("Microsoft Teams")];
        let none = HashMap::new();
        let top = |q: &str| search_apps(&list, &Plan::parse(q), &none);
        assert_eq!(top("calc").0[0].name, "Calculator");
        assert_eq!(top("vsc").0[0].name, "Visual Studio Code", "initials");
        assert_eq!(top("code").0[0].name, "Visual Studio Code", "word start");
        let (strong, weak) = top("tms");
        assert!(strong.is_empty(), "fuzzy-only matches are marked weak");
        assert_eq!(weak[0].name, "Microsoft Teams");
        let mut points = HashMap::new();
        points.insert(app("Microsoft Teams").key(), 500);
        let ranked: Vec<String> = search_apps(&list, &Plan::parse("te"), &points).0.into_iter().map(|h| h.name).collect();
        assert_eq!(ranked[0], "Microsoft Teams", "often-launched apps rise");
    }

    #[test]
    fn highlights_matched_text() {
        let w = Plan::parse("rep").words;
        let (_, _, r) = match_all("my-report.pdf", None, &w, false, None, true).unwrap();
        assert_eq!(r, vec![3..6]);
        let (s, _, r) = match_all("Visual Studio Code", None, &Plan::parse("vsc").words, true, None, true).unwrap();
        assert_eq!(s, Strength::Fuzzy);
        assert_eq!(r, vec![0..1, 7..8, 14..15]);
        // Scoring without highlights gives the same score.
        let (s2, score2, r2) = match_all("Visual Studio Code", None, &Plan::parse("vsc").words, true, None, false).unwrap();
        let (_, score, _) = match_all("Visual Studio Code", None, &Plan::parse("vsc").words, true, None, true).unwrap();
        assert_eq!((s2, score2), (s, score));
        assert!(r2.is_empty());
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
    crate::index::crawl(&index, r, r, &root, &crate::index::Excludes::new(&[]), &AtomicBool::new(false), &AtomicUsize::new(0));
    let ix = index.read().unwrap();
    println!("crawled {} entries ({} distinct names) in {:?}", ix.len(), ix.names.len(), t.elapsed());
    let ctx = Context { home: dirs::home_dir(), ..Default::default() };
    let points = HashMap::new();
    for q in ["a", "report", "notes ext:txt", "chrome", r"src\main.rs", "dwnld"] {
        let t = Instant::now();
        let hits = search_index(&ix, &Plan::parse(q), &ctx, &points, &|| false).unwrap();
        println!("{q:>14}: {:>3} hits in {:>8.1?}  first: {:?}", hits.len(), t.elapsed(), hits.first().map(|h| h.path.clone()));
    }
    let file = std::env::temp_dir().join("folio-bench-index.bin");
    let t = Instant::now();
    ix.save(&file).unwrap();
    let saved = t.elapsed();
    let t = Instant::now();
    let loaded = Index::load(&file).unwrap();
    println!("save {saved:?}, load {:?}, file {} MB", t.elapsed(), std::fs::metadata(&file).unwrap().len() >> 20);
    assert_eq!(loaded.len(), ix.len());
    let _ = std::fs::remove_file(file);
}
