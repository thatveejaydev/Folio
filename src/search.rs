//! Matching and ranking for the search palette: apps first (strong matches only), then
//! files and folders from the index.
//!
//! Matching is case-insensitive: exact name, then name without extension, prefix, start of a
//! word inside the name (`rep` finds `my-report.pdf`, `Report` in `AnnualReport`), anywhere
//! in the name, and finally (only when little else matched) one typo at a word start or fuzzy
//! in-order letters. Several words each match their own text, ranking higher in the typed
//! order; a word missing from the name may start a word in a folder above the item
//! (`projects folio`). A word with `\` constrains the folders above the item (`proj\readme`). The filter box's
//! terms work too: `ext:pdf,docx`, `type:folder`, `size:>10mb`, `modified:week`, `*`/`?`.
//!
//! Each distinct name that could match is matched once per search; then every item carrying
//! a matching name is checked against the filters and fully ranked before the best are kept,
//! so filters and usage can't lose results to a cut-off. Names that could match are found by
//! scanning all lower-cased names for the query's text at once (or, while typing, only the
//! previous keystroke's matches), items through a name → items table, and the typo/fuzzy pass
//! skips names lacking the letters it needs; a test checks this always gives what matching
//! every name and item would.
//!
//! Ranking favours things opened from the palette before (recently and often, and most of
//! all for the same query), items in the user's profile, recently modified and shallower
//! items, and pushes down caches, dependencies and system folders.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::apps::{self, App};
use crate::fs::{self, Visibility};
use crate::index::{F_DIR, F_HIDDEN, F_SYSTEM, Index, NO_PARENT, Names, Node, Uid, char_mask};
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
    /// A web search (opens `url` in the browser).
    Web { provider: u64, url: String, icon: crate::web::ProviderIcon },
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
            HitKind::Web { provider, .. } => format!("web:{provider}"),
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
/// Days for a Windows recent item's points to halve.
const RECENT_HALF_DAYS: f64 = 7.0;
/// Points for something opened just now in any app (less than a few Quickdraw launches).
const RECENT_POINTS: f64 = 200.0;

/// What was opened from the palette, and for which queries.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub launches: HashMap<String, LaunchStat>,
    pub picks: Vec<Pick>,
    /// Windows' Recent items (files and folders opened in any app, Folio included): key →
    /// last opened.
    pub recent: Arc<HashMap<String, u64>>,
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
    /// Ranking points per key for `query`: frequent and recent launches, and what Windows lists
    /// as recently opened, rise a little; items
    /// picked before for the same (or a similar) query rise a lot. One fresh pick for the
    /// exact query is worth more than the step from a word-start to a prefix match.
    pub fn points(&self, query: &str, now: u64) -> HashMap<String, i32> {
        let mut out: HashMap<String, i32> = HashMap::new();
        for (key, &last) in self.recent.iter() {
            let days = now.saturating_sub(last) as f64 / 86_400.0;
            let p = (RECENT_POINTS * 0.5f64.powf(days / RECENT_HALF_DAYS)) as i32;
            if p > 0 {
                out.insert(key.clone(), p);
            }
        }
        for (key, l) in &self.launches {
            let w = decay(l.count, l.last, now, LAUNCH_HALF_DAYS);
            let p = ((w.ln_1p() * 150.0) as i32).min(400);
            if p > 0 {
                *out.entry(key.clone()).or_default() += p;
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

// ---- pick log -------------------------------------------------------------------------

/// Quickdraw's local log of what was opened for which query and where it ranked, for
/// measuring ranking (`quickdraw-picks.tsv` next to the index; never sent anywhere).
pub fn pick_log_path() -> Option<PathBuf> {
    crate::index::index_path().map(|p| p.with_file_name("quickdraw-picks.tsv"))
}

/// Largest the pick log grows before its older half is dropped.
const PICK_LOG_MAX: u64 = 512 * 1024;

/// Appends a pick: when, its position in the list (0 = top), how many results were shown,
/// its key and the query.
pub fn log_pick(query: &str, rank: usize, shown: usize, key: &str, now: u64) {
    use std::io::Write;
    let Some(path) = pick_log_path() else { return };
    let clean = |t: &str| t.replace(['\t', '\n', '\r'], " ");
    let line = format!("{now}\t{rank}\t{shown}\t{}\t{}\n", clean(key), clean(query.trim()));
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > PICK_LOG_MAX) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let cut = text.len() / 2;
            let start = text[cut..].find('\n').map_or(text.len(), |k| cut + k + 1);
            let _ = std::fs::write(&path, &text[start..]);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
/// One line of the pick log.
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedPick {
    pub when: u64,
    pub rank: usize,
    pub shown: usize,
    pub key: String,
    pub query: String,
}

#[cfg(test)]
pub fn parse_pick_log(text: &str) -> Vec<LoggedPick> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(5, '\t');
            Some(LoggedPick {
                when: f.next()?.parse().ok()?,
                rank: f.next()?.parse().ok()?,
                shown: f.next()?.parse().ok()?,
                key: f.next()?.to_string(),
                query: f.next()?.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
/// How well picks ranked: share opened from the top result, from the top three, and the
/// mean reciprocal rank (1 = always the top result).
#[derive(Clone, Copy, Debug, Default)]
pub struct RankStats {
    pub picks: usize,
    pub top1: usize,
    pub top3: usize,
    pub missing: usize,
    rr: f64,
}

#[cfg(test)]
impl RankStats {
    /// Adds a pick at `rank` (0 = top), or `None` when it wasn't listed at all.
    pub fn add(&mut self, rank: Option<usize>) {
        self.picks += 1;
        match rank {
            Some(r) => {
                self.top1 += (r == 0) as usize;
                self.top3 += (r < 3) as usize;
                self.rr += 1.0 / (r + 1) as f64;
            }
            None => self.missing += 1,
        }
    }

    pub fn mrr(&self) -> f64 {
        if self.picks == 0 { 0.0 } else { self.rr / self.picks as f64 }
    }
}

#[cfg(test)]
impl std::fmt::Display for RankStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pct = |n: usize| if self.picks == 0 { 0.0 } else { n as f64 * 100.0 / self.picks as f64 };
        write!(
            f,
            "{} picks: top {:.0}%, top 3 {:.0}%, not listed {:.0}%, MRR {:.3}",
            self.picks,
            pct(self.top1),
            pct(self.top3),
            pct(self.missing),
            self.mrr()
        )
    }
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
    /// One letter wrong, missing, extra or swapped at the start of a word.
    Typo,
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
            Strength::Typo => 300,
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

/// Whether `a` (any case) and `b` (lower-case) differ by at most one letter added, removed,
/// changed, or two neighbours swapped.
fn within_one(a: &[u8], b: &[u8]) -> bool {
    let eq = |x: u8, y: u8| x.to_ascii_lowercase() == y;
    match a.len() as isize - b.len() as isize {
        0 => {
            let mut diff = (0..a.len()).filter(|&k| !eq(a[k], b[k]));
            match (diff.next(), diff.next(), diff.next()) {
                (None, _, _) | (Some(_), None, _) => true,
                (Some(p), Some(q), None) => q == p + 1 && eq(a[p], b[q]) && eq(a[q], b[p]),
                _ => false,
            }
        }
        d @ (1 | -1) => {
            // Walk both; the longer one may skip one letter.
            let (mut i, mut j, mut skipped) = (0, 0, false);
            while i < a.len() && j < b.len() {
                if eq(a[i], b[j]) {
                    i += 1;
                    j += 1;
                } else if skipped {
                    return false;
                } else {
                    skipped = true;
                    if d == 1 { i += 1 } else { j += 1 }
                }
            }
            true
        }
        _ => false,
    }
}

/// A word of 4+ letters one typo away from text starting at a word start (`reciept` →
/// `receipt.pdf`, `calcualtor` → `Calculator`). Short words must keep their first letter.
/// Returns the matched byte span of `hay`.
fn typo(name: &[u8], hay: &[u8], needle: &[u8], offsets_ok: bool) -> Option<Range<usize>> {
    let n = needle.len();
    if n < 4 {
        return None;
    }
    let (n0, n1) = (needle[0], needle[1]);
    let lower = |i: usize| hay.get(i).map_or(0, u8::to_ascii_lowercase);
    for i in 0..hay.len() {
        // Text one typo away starts with one of the word's first two letters, or has one
        // second (a wrong or extra first letter).
        let (c0, c1) = (lower(i), lower(i + 1));
        if !(c0 == n0 || c0 == n1 || c1 == n0 || c1 == n1) || (n < 6 && c0 != n0) {
            continue;
        }
        let start = if offsets_ok { is_boundary(name, i) } else { i == 0 || !hay[i - 1].is_ascii_alphanumeric() };
        if !start {
            continue;
        }
        for len in [n, n - 1, n + 1] {
            if i + len <= hay.len() && within_one(&hay[i..i + len], needle) {
                return Some(i..i + len);
            }
        }
    }
    None
}

/// How one word matched a name.
struct WordMatch {
    strength: Strength,
    bonus: i32,
    /// Where the word's text sits in the (folded) name; `None` for initials, fuzzy and
    /// wildcard matches.
    span: Option<Range<usize>>,
    ranges: Vec<Range<usize>>,
}

/// How well one word matches a name. `folded` is the lower-case name for non-ASCII names.
/// `loose` also allows typos and fuzzy letters. Text in `claimed` (taken by other words of
/// the query) isn't matched again. Highlight ranges are only built when `want_ranges` is set
/// (the final few results).
fn match_word(
    name: &str,
    folded: Option<&str>,
    word: &Word,
    loose: bool,
    initials: Option<&str>,
    want_ranges: bool,
    claimed: &[Range<usize>],
) -> Option<WordMatch> {
    let w = word.text.as_str();
    if word.wildcard {
        return fs::name_matches(name, w).then(|| WordMatch { strength: Strength::Substring, bonus: 0, span: None, ranges: Vec::new() });
    }
    // Lower-casing may change byte offsets; highlight on the lower-cased text only when the
    // lengths agree.
    let hay = folded.unwrap_or(name).as_bytes();
    let needle = w.as_bytes();
    let offsets_ok = hay.len() == name.len();
    let found = |strength, bonus, span: Range<usize>| {
        let ranges = if offsets_ok && want_ranges { vec![span.clone()] } else { Vec::new() };
        Some(WordMatch { strength, bonus, span: Some(span), ranges })
    };
    let stem_len = || hay.iter().rposition(|&b| b == b'.').filter(|&d| d > 0).unwrap_or(hay.len());
    let mut best: Option<(Strength, i32, usize)> = None;
    let mut at = find_ci(hay, needle, 0);
    while let Some(i) = at {
        let end = i + needle.len();
        if !claimed.iter().any(|r| r.start < end && i < r.end) {
            let (s, bonus) = if i == 0 && end == hay.len() {
                (Strength::Exact, 0)
            } else if i == 0 && end == stem_len() {
                (Strength::Stem, 0)
            } else if i == 0 {
                (Strength::Prefix, 0)
            } else if offsets_ok && is_boundary(name.as_bytes(), i) {
                (Strength::WordStart, 0)
            } else {
                // Earlier is better.
                (Strength::Substring, -(i.min(40) as i32))
            };
            if best.is_none_or(|(b, _, _)| s > b) {
                best = Some((s, bonus, i));
            }
            if s >= Strength::WordStart {
                break;
            }
        }
        at = find_ci(hay, needle, i + 1);
    }
    if let Some((s, bonus, i)) = best {
        return found(s, bonus, i..i + needle.len());
    }
    if let Some(ini) = initials {
        if needle.len() >= 2 && ini.starts_with(w) {
            return Some(WordMatch { strength: Strength::Initials, bonus: 0, span: None, ranges: Vec::new() });
        }
    }
    if loose && needle.len() >= 2 {
        if let Some(span) = typo(name.as_bytes(), hay, needle, offsets_ok).filter(|s| !claimed.iter().any(|r| r.start < s.end && s.start < r.end)) {
            return found(Strength::Typo, 0, span);
        }
        let (bonus, ranges) = fuzzy(name, w, want_ranges)?;
        return Some(WordMatch { strength: Strength::Fuzzy, bonus, span: None, ranges });
    }
    None
}

/// Bonus for a multi-word query whose words appear in the name in the typed order, most when
/// they're side by side (`annual report` → `Annual_Report.pdf`).
fn order_bonus(hay: &[u8], spans: &[Option<Range<usize>>]) -> i32 {
    let mut adjacent = true;
    let mut prev: Option<&Range<usize>> = None;
    for s in spans {
        let Some(s) = s else { return 0 };
        if let Some(p) = prev {
            if s.start < p.end {
                return 0;
            }
            adjacent &= s.start - p.end <= 1 && hay[p.end..s.start].iter().all(|b| !b.is_ascii_alphanumeric());
        }
        prev = Some(s);
    }
    if adjacent { 80 } else { 30 }
}

/// Matches the query's words against a name, each against its own part of the name (longer
/// words first, so `re report` doesn't find `report` twice). Returns which words matched (a
/// bit per word), the weakest strength, the score (averaged over the matched words, plus an
/// order bonus when all matched) and highlights. With `partial` unset, every word must match.
fn match_words(
    name: &str,
    folded: Option<&str>,
    words: &[Word],
    loose: bool,
    initials: Option<&str>,
    want_ranges: bool,
    partial: bool,
) -> Option<(u32, Strength, i32, Vec<Range<usize>>)> {
    // Runs for every distinct name in the index: no allocations unless highlighting.
    if let [word] = words {
        let m = match_word(name, folded, word, loose, initials, want_ranges, &[])?;
        return Some((1, m.strength, m.strength.score() + m.bonus, m.ranges));
    }
    // The first TRACKED words claim text and count for the order bonus (more are rare).
    const TRACKED: usize = 8;
    let tracked = words.len().min(TRACKED);
    let mut order = [0usize; TRACKED];
    for (k, o) in order.iter_mut().enumerate() {
        *o = k;
    }
    order[..tracked].sort_by_key(|&k| Reverse(words[k].text.len()));
    let mut claimed: [Range<usize>; TRACKED] = std::array::from_fn(|_| 0..0);
    let mut claims = 0;
    let mut spans: [Option<Range<usize>>; TRACKED] = std::array::from_fn(|_| None);
    let mut mask = 0u32;
    let mut matched = 0i32;
    let mut weakest = Strength::Exact;
    let mut score = 0;
    let mut ranges = Vec::new();
    for k in order[..tracked].iter().copied().chain(tracked..words.len()) {
        let Some(m) = match_word(name, folded, &words[k], loose, initials, want_ranges, &claimed[..claims]) else {
            if partial {
                continue;
            }
            return None;
        };
        mask |= 1 << k.min(31);
        weakest = weakest.min(m.strength);
        score += m.strength.score() + m.bonus;
        ranges.extend(m.ranges);
        matched += 1;
        if let Some(s) = m.span.filter(|_| k < TRACKED) {
            claimed[claims] = s.clone();
            claims += 1;
            spans[k] = Some(s);
        }
    }
    if matched == 0 {
        return None;
    }
    if matched > 1 {
        score /= matched;
    }
    if matched == words.len() as i32 && words.len() <= TRACKED {
        score += order_bonus(folded.unwrap_or(name).as_bytes(), &spans[..words.len()]);
    }
    ranges.sort_by_key(|r| r.start);
    Some((mask, weakest, score, ranges))
}

/// Every word must match; returns the weakest strength, total score and highlights.
fn match_all(
    name: &str,
    folded: Option<&str>,
    words: &[Word],
    loose: bool,
    initials: Option<&str>,
    want_ranges: bool,
) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    match_words(name, folded, words, loose, initials, want_ranges, false).map(|(_, s, score, r)| (s, score, r))
}

/// `match_all` for a name that isn't in the index's name table.
fn match_text(name: &str, words: &[Word], loose: bool, initials: Option<&str>) -> Option<(Strength, i32, Vec<Range<usize>>)> {
    let low = (!name.is_ascii()).then(|| name.to_lowercase());
    match_all(name, low.as_deref(), words, loose, initials, true)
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

/// Whether `needle` (lower-case) starts a word in name `id`.
fn name_has_word(names: &Names, id: u32, needle: &str) -> bool {
    let name = names.get(id);
    let hay = names.folded(id).unwrap_or(name).as_bytes();
    let offsets_ok = hay.len() == name.len();
    let mut at = find_ci(hay, needle.as_bytes(), 0);
    while let Some(i) = at {
        if if offsets_ok { is_boundary(name.as_bytes(), i) } else { i == 0 || !hay[i - 1].is_ascii_alphanumeric() } {
            return true;
        }
        at = find_ci(hay, needle.as_bytes(), i + 1);
    }
    false
}

/// Whether each word in `missing` (a bit per word) starts a word in some folder above `i`.
fn path_words_ok(ix: &Index, i: u32, words: &[Word], mut missing: u32) -> bool {
    for a in ancestors(ix, i) {
        let id = ix.nodes[a as usize].name;
        for (k, w) in words.iter().enumerate() {
            if missing & (1 << k) != 0 && name_has_word(&ix.names, id, &w.text) {
                missing &= !(1 << k);
            }
        }
        if missing == 0 {
            return true;
        }
    }
    false
}

/// What a query word matched in a parent folder instead of the name costs.
const PATH_WORD_COST: i32 = 150;

/// A name's match: its score, and for a name matching only some of the query's words, which
/// (the others must match folders above the item).
#[derive(Clone, Copy)]
struct NameScore {
    score: i32,
    /// Bit per word matched in the name when only some did; 0 when all did.
    partial: u8,
}

const NOTHING: NameScore = NameScore { score: NO_MATCH, partial: 0 };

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
    if threads <= 1 {
        return f(0..total).map(|v| vec![v]);
    }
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

/// The order results are listed in: best score first, then by name, then by index position
/// (so the same index and query always give the same list).
fn result_order(ix: &Index, a: &(i32, u32), b: &(i32, u32)) -> std::cmp::Ordering {
    b.0.cmp(&a.0).then_with(|| ix.name(a.1).cmp(ix.name(b.1))).then(a.1.cmp(&b.1))
}

/// The best `keep` results in [`result_order`], collected without sorting everything.
struct TopK<'a> {
    ix: &'a Index,
    keep: usize,
    items: Vec<(i32, u32)>,
    /// The lowest score among the best `keep` so far, once there are that many.
    floor: Option<i32>,
}

impl<'a> TopK<'a> {
    fn new(ix: &'a Index, keep: usize) -> Self {
        TopK { ix, keep: keep.max(1), items: Vec::new(), floor: None }
    }

    /// Whether an item scoring at most `best` could still make the cut.
    fn could_enter(&self, best: i32) -> bool {
        self.floor.is_none_or(|f| best >= f)
    }

    fn push(&mut self, item: (i32, u32)) {
        if self.could_enter(item.0) {
            self.items.push(item);
            if self.items.len() >= self.keep * 2 + 64 {
                self.prune();
            }
        }
    }

    fn prune(&mut self) {
        if self.items.len() > self.keep {
            let ix = self.ix;
            self.items.select_nth_unstable_by(self.keep - 1, |a, b| result_order(ix, a, b));
            self.items.truncate(self.keep);
            self.floor = Some(self.items[self.keep - 1].0);
        }
    }

    /// Merges per-thread results: the best `keep`, in order.
    fn finish(ix: &Index, keep: usize, parts: impl IntoIterator<Item = Vec<(i32, u32)>>) -> Vec<(i32, u32)> {
        let mut all: Vec<(i32, u32)> = parts.into_iter().flatten().collect();
        all.sort_by(|a, b| result_order(ix, a, b));
        all.truncate(keep);
        all
    }
}

/// Everything ranking one name or item needs for one search.
struct Ranker<'a> {
    ix: &'a Index,
    plan: &'a Plan,
    ctx: &'a Context,
    now: u32,
    home: Option<u32>,
    any_folders: bool,
    /// Plain multi-word queries may name folders above the item: `projects folio` finds the
    /// `folio` folder in `Projects`.
    path_words: bool,
    all_words: u32,
    /// Files and folders opened before, by folder: (parent, lower-case name, points).
    used: HashMap<u32, Vec<(String, i32)>>,
}

impl<'a> Ranker<'a> {
    fn new(ix: &'a Index, plan: &'a Plan, ctx: &'a Context, points: &HashMap<String, i32>) -> Self {
        let mut used: HashMap<u32, Vec<(String, i32)>> = HashMap::new();
        for (key, &p) in points {
            let Some(path) = key.strip_prefix("file:") else { continue };
            let path = Path::new(path);
            if let (Some(parent), Some(name)) = (path.parent().and_then(|d| ix.lookup_dir(d)), path.file_name()) {
                used.entry(parent).or_default().push((name.to_string_lossy().into_owned(), p));
            }
        }
        Ranker {
            ix,
            plan,
            ctx,
            now: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0),
            home: ctx.home.as_deref().and_then(|h| ix.lookup_dir(h)),
            any_folders: plan.words.iter().any(|w| !w.folders.is_empty()),
            path_words: (2..=8).contains(&plan.words.len())
                && plan.words.iter().all(|w| !w.wildcard && w.folders.is_empty() && w.text.chars().count() >= 2),
            all_words: (1u32 << plan.words.len().min(31)) - 1,
            used,
        }
    }

    /// How name `id` matches. The loose pass (typos, fuzzy) only adds what the first didn't.
    fn score_name(&self, id: u32, loose: bool) -> NameScore {
        let (ix, words) = (self.ix, &self.plan.words);
        let name = ix.names.get(id);
        if !ext_ok(name, self.plan.filter.exts()) {
            return NOTHING;
        }
        if words.is_empty() {
            return NameScore { score: 0, partial: 0 };
        }
        match match_words(name, ix.names.folded(id), words, loose, None, false, self.path_words && !loose) {
            Some((mask, s, score, _)) if mask == self.all_words => {
                if !loose || s <= Strength::Typo { NameScore { score, partial: 0 } } else { NOTHING }
            }
            Some((mask, s, score, _)) if s >= Strength::WordStart => NameScore { score, partial: mask as u8 },
            _ => NOTHING,
        }
    }

    /// Item `i` (whose name scored `ns`) after the filters, with every score part except
    /// [`place_bonus`] (at most [`MAX_PLACE_BONUS`]); `None` when filtered out.
    fn rank_local(&self, i: u32, ns: NameScore) -> Option<i32> {
        let (ix, plan) = (self.ix, self.plan);
        let n = &ix.nodes[i as usize];
        let NameScore { score: mut s, partial } = ns;
        if s == NO_MATCH || n.is_deleted() || n.parent == NO_PARENT {
            return None;
        }
        let is_dir = n.flags & F_DIR != 0;
        let exts = plan.filter.exts();
        if plan.filter.kind().is_some_and(|d| d != is_dir) || (!exts.is_empty() && is_dir) {
            return None;
        }
        if n.flags & (F_HIDDEN | F_SYSTEM) != 0 && !self.ctx.visibility.allows(attrs_of(n.flags)) {
            return None;
        }
        if !plan.filter.modified_ok((n.mtime > 0).then(|| UNIX_EPOCH + Duration::from_secs(n.mtime as u64))) {
            return None;
        }
        if self.any_folders && !folders_ok(ix, i, &plan.words) {
            return None;
        }
        if partial != 0 {
            let missing = self.all_words & !(partial as u32);
            if !path_words_ok(ix, i, &plan.words, missing) {
                return None;
            }
            s -= PATH_WORD_COST * missing.count_ones() as i32;
        }
        Some(s + local_bonus(ix, n, self.now) + self.usage_points(n))
    }

    fn usage_points(&self, n: &Node) -> i32 {
        let Some(list) = self.used.get(&n.parent) else { return 0 };
        let name = self.ix.names.folded(n.name).unwrap_or(self.ix.names.get(n.name));
        list.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or(0, |(_, p)| *p)
    }

    fn place(&self, i: u32) -> i32 {
        place_bonus(self.ix, i, self.home)
    }

    /// Whether name `id` could match every word loosely: a typo leaves out at most one of a
    /// word's letters, fuzzy and exact matches none (letters outside a–z, 0–9 and common
    /// separators aren't checked).
    fn may_match_loosely(&self, id: u32, word_masks: &[(u64, usize)]) -> bool {
        let have = self.ix.names.mask(id);
        word_masks.iter().all(|&(want, len)| match (want & !have).count_ones() {
            0 => true,
            1 => len >= 4,
            _ => false,
        })
    }
}

/// Reused by one search thread between keystrokes.
#[derive(Default)]
pub struct SearchCache {
    by_name: Option<ByName>,
    last: Option<LastNames>,
}

/// Every item grouped by name, so a search visits only items whose name matched.
struct ByName {
    key: (Uid, usize, usize, u64),
    starts: Vec<u32>,
    items: Vec<u32>,
}

fn by_name_key(ix: &Index) -> (Uid, usize, usize, u64) {
    (ix.names.uid(), ix.names.len(), ix.nodes.len(), ix.renames())
}

impl ByName {
    fn build(ix: &Index) -> ByName {
        let n = ix.names.len();
        let mut starts = vec![0u32; n + 1];
        for node in &ix.nodes {
            starts[node.name as usize + 1] += 1;
        }
        for k in 0..n {
            starts[k + 1] += starts[k];
        }
        let mut fill = starts.clone();
        let mut items = vec![0u32; ix.nodes.len()];
        for (i, node) in ix.nodes.iter().enumerate() {
            let at = &mut fill[node.name as usize];
            items[*at as usize] = i as u32;
            *at += 1;
        }
        ByName { key: by_name_key(ix), starts, items }
    }

    fn items(&self, name: u32) -> &[u32] {
        &self.items[self.starts[name as usize] as usize..self.starts[name as usize + 1] as usize]
    }
}

/// The names that held the last query's words.
struct LastNames {
    uid: Uid,
    /// Names in the table then (later ones weren't checked).
    names: usize,
    words: Vec<String>,
    any: bool,
    ids: Vec<u32>,
}

/// IDs in `ids` (a range of name IDs) whose lower-cased name contains `needle`, ascending.
fn names_containing(names: &Names, needle: &[u8], ids: Range<usize>, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<u32>> {
    let low = names.low();
    let base = ids.start;
    let parts = parallel(ids.len(), |r| {
        let finder = memchr::memmem::Finder::new(needle);
        let (first, end) = (base + r.start, base + r.end);
        let hi = names.low_start(end);
        let mut out = Vec::new();
        let mut id = first;
        let mut check = first + 65_536;
        // Names are separated by 0 bytes, so a match never spans two names.
        while let Some(k) = finder.find(&low[names.low_start(id)..hi]) {
            let at = names.low_start(id) + k;
            while names.low_start(id + 1) <= at {
                id += 1;
            }
            out.push(id as u32);
            id += 1;
            if id >= check {
                if cancelled() {
                    return None;
                }
                check = id + 65_536;
            }
        }
        Some(out)
    })?;
    Some(parts.concat())
}

/// The IDs in `ids` that `keep` accepts, in order.
fn filter_ids(ids: &[u32], keep: impl Fn(u32) -> bool + Sync, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<u32>> {
    let parts = parallel(ids.len(), |r| {
        let mut out = Vec::new();
        for (k, &id) in ids[r].iter().enumerate() {
            if k % 65_536 == 65_535 && cancelled() {
                return None;
            }
            if keep(id) {
                out.push(id);
            }
        }
        Some(out)
    })?;
    Some(parts.concat())
}

/// Names whose lower-cased text holds every one of `words` (or, with `any`, at least one),
/// ascending. When every word only grew since the last search, only the last result and
/// names added since are checked.
fn text_candidates(ix: &Index, words: &[&str], any: bool, cache: &mut SearchCache, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<u32>> {
    let names = &ix.names;
    let total = names.len();
    let holds = |id: u32| {
        let text = names.low_name(id);
        let has = |w: &&str| memchr::memmem::find(text, w.as_bytes()).is_some();
        if any { words.iter().any(has) } else { words.iter().all(has) }
    };
    let last = cache.last.take().filter(|l| {
        l.uid == names.uid()
            && l.names <= total
            && l.any == any
            && l.words.len() == words.len()
            && l.words.iter().zip(words).all(|(old, new)| new.contains(old.as_str()))
    });
    let (mut ids, from) = match last {
        Some(l) => (filter_ids(&l.ids, holds, cancelled)?, l.names),
        None => (Vec::new(), 0),
    };
    if from < total {
        let fresh = if any {
            let mut v = Vec::new();
            for w in words {
                v.extend(names_containing(names, w.as_bytes(), from..total, cancelled)?);
            }
            v.sort_unstable();
            v.dedup();
            v
        } else {
            let longest = words.iter().max_by_key(|w| w.len()).copied().unwrap_or_default();
            let found = names_containing(names, longest.as_bytes(), from..total, cancelled)?;
            if words.len() > 1 { filter_ids(&found, holds, cancelled)? } else { found }
        };
        ids.extend(fresh);
    }
    cache.last = Some(LastNames { uid: names.uid(), names: total, words: words.iter().map(|w| w.to_string()).collect(), any, ids: ids.clone() });
    Some(ids)
}

/// Searches the index: the best results first (more than [`MAX_FILES`] for a `size:`
/// search, to be checked with [`filter_sizes`] outside the index lock). `cancelled` is polled
/// so a newer keystroke can abandon this search.
///
/// Gives exactly what scoring every name and item would (see `matches_brute_force` in the
/// tests), visiting far fewer: only names holding the query's text (found by scanning all
/// names at once, or narrowed from the previous keystroke), only items with those names, and
/// in the loose pass only names that have the letters a typo or fuzzy match needs.
pub fn search_index(
    ix: &Index,
    plan: &Plan,
    ctx: &Context,
    points: &HashMap<String, i32>,
    cache: &mut SearchCache,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<Hit>> {
    if plan.is_empty() {
        return Some(Vec::new());
    }
    let r = Ranker::new(ix, plan, ctx, points);
    let keep = if plan.has_size() { SIZE_CANDIDATES } else { MAX_FILES };
    if cache.by_name.as_ref().is_none_or(|b| b.key != by_name_key(ix)) {
        cache.by_name = Some(ByName::build(ix));
    }

    // 1. Names that could match: those holding every word's text (any word's, when words may
    //    match folders), unless some word can't be looked up as text.
    let text_words: Vec<&str> = plan.words.iter().filter(|w| !w.wildcard).map(|w| w.text.as_str()).collect();
    let candidates = if text_words.is_empty() { None } else { Some(text_candidates(ix, &text_words, r.path_words, cache, cancelled)?) };
    let by_name = cache.by_name.as_ref()?;

    let score_names = |count: usize, id_at: &(dyn Fn(usize) -> Option<u32> + Sync), loose: bool| -> Option<Vec<(u32, NameScore)>> {
        let parts = parallel(count, |range| {
            let mut out = Vec::new();
            for k in range {
                if k % 65_536 == 65_535 && cancelled() {
                    return None;
                }
                let Some(id) = id_at(k) else { continue };
                let s = r.score_name(id, loose);
                if s.score != NO_MATCH {
                    out.push((id, s));
                }
            }
            Some(out)
        })?;
        Some(parts.concat())
    };

    // 2. The items with those names: filters, full ranking, best `keep` per thread.
    let scan = |list: &[(u32, NameScore)]| -> Option<(usize, Vec<Vec<(i32, u32)>>)> {
        let parts = parallel(list.len(), |range| {
            let mut top = TopK::new(ix, keep);
            let mut eligible = 0usize;
            let mut visited = 0usize;
            for &(id, ns) in &list[range] {
                for &i in by_name.items(id) {
                    visited += 1;
                    if visited % 65_536 == 0 && cancelled() {
                        return None;
                    }
                    let Some(local) = r.rank_local(i, ns) else { continue };
                    eligible += 1;
                    if top.could_enter(local + MAX_PLACE_BONUS) {
                        top.push((local + r.place(i), i));
                    }
                }
            }
            top.prune();
            Some((eligible, top.items))
        })?;
        Some(parts.into_iter().fold((0, Vec::new()), |(e, mut all), (pe, items)| {
            all.push(items);
            (e + pe, all)
        }))
    };

    let total = ix.names.len();
    let first = match &candidates {
        Some(ids) => score_names(ids.len(), &|k| Some(ids[k]), false)?,
        None => score_names(total, &|k| Some(k as u32), false)?,
    };
    let (eligible, mut found) = scan(&first)?;
    if eligible < MAX_FILES && plan.words.iter().any(|w| !w.wildcard && w.text.chars().count() >= 3) {
        // Typos and fuzzy letters fill in when little matched directly.
        let mut seen = vec![false; total];
        for &(id, _) in &first {
            seen[id as usize] = true;
        }
        let masks: Vec<(u64, usize)> = plan.words.iter().filter(|w| !w.wildcard).map(|w| (char_mask(w.text.as_bytes()), w.text.len())).collect();
        let loose = score_names(total, &|k| (!seen[k] && r.may_match_loosely(k as u32, &masks)).then_some(k as u32), true)?;
        found.extend(scan(&loose)?.1);
    }
    if cancelled() {
        return None;
    }
    Some(hits_of(ix, plan, TopK::finish(ix, keep, found)))
}

/// Result rows for ranked items.
fn hits_of(ix: &Index, plan: &Plan, found: Vec<(i32, u32)>) -> Vec<Hit> {
    found
        .into_iter()
        .map(|(score, i)| {
            let n = ix.nodes[i as usize];
            let name = ix.name(i).to_string();
            let highlight = if plan.words.is_empty() {
                Vec::new()
            } else {
                match_words(&name, ix.names.folded(n.name), &plan.words, true, None, true, true).map(|m| m.3).unwrap_or_default()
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
        .collect()
}

/// [`search_index`] the slow, obvious way: every name, every item, full sort. The tests
/// check that both always agree.
#[cfg(test)]
fn search_index_brute_force(ix: &Index, plan: &Plan, ctx: &Context, points: &HashMap<String, i32>) -> Vec<Hit> {
    if plan.is_empty() {
        return Vec::new();
    }
    let r = Ranker::new(ix, plan, ctx, points);
    let keep = if plan.has_size() { SIZE_CANDIDATES } else { MAX_FILES };
    let scores: Vec<NameScore> = (0..ix.names.len() as u32).map(|id| r.score_name(id, false)).collect();
    let rank_all = |scores: &[NameScore]| -> (usize, Vec<(i32, u32)>) {
        let mut out = Vec::new();
        for i in 0..ix.nodes.len() as u32 {
            if let Some(local) = r.rank_local(i, scores[ix.nodes[i as usize].name as usize]) {
                out.push((local + r.place(i), i));
            }
        }
        (out.len(), out)
    };
    let (eligible, mut found) = rank_all(&scores);
    if eligible < MAX_FILES && plan.words.iter().any(|w| !w.wildcard && w.text.chars().count() >= 3) {
        let loose: Vec<NameScore> =
            (0..ix.names.len()).map(|id| if scores[id].score != NO_MATCH { NOTHING } else { r.score_name(id as u32, true) }).collect();
        found.extend(rank_all(&loose).1);
    }
    found.sort_by(|a, b| result_order(ix, a, b));
    found.truncate(keep);
    hits_of(ix, plan, found)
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
    /// Web searches: the keyword's (alone), or the fallback.
    pub web: Vec<Hit>,
    /// List `web` first (nothing else matched well, so Enter searches the web).
    pub web_first: bool,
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
                let mut cache = SearchCache::default();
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
                        search_index(&ix, &plan, &ctx, &points, &mut cache, &cancelled)
                    };
                    let Some(files) = files.and_then(|f| filter_sizes(f, &plan, &cancelled)) else { continue };
                    if cancelled() {
                        continue;
                    }
                    done(Results { query, collections, apps: app_hits, files, more_apps, web: Vec::new(), web_first: false });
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
        let hits = search_index(ix, &plan, ctx, &points, &mut SearchCache::default(), &|| false).unwrap();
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
        let (strong, _) = top("calcualtor");
        assert_eq!(strong[0].name, "Calculator", "a typo still finds the app");
    }

    /// Queries people type and what should come first. Add a case for every ranking miss
    /// worth fixing, so later tuning can't bring it back.
    #[test]
    fn regression_queries() {
        let ix = index_of(&[
            (r"Users\me\Documents\Budget 2024.xlsx", false),
            (r"Users\me\Documents\old\budget-2019.xlsx", false),
            (r"Users\me\Documents\Report annual.docx", false),
            (r"Users\me\Documents\Annual_Report.pdf", false),
            (r"Users\me\Downloads\receipt-amazon.pdf", false),
            (r"Users\me\Downloads\recipes.txt", false),
            (r"Users\me\Projects\folio", true),
            (r"Users\me\Projects\folio\README.md", false),
            (r"Users\me\Projects\folio\src\main.rs", false),
            (r"Users\me\Projects\other\src\main.rs", false),
            (r"Users\me\Music\folio.mp3", false),
            (r"Users\me\AppData\Local\cache\annual report.tmp", false),
        ]);
        let cases: &[(&str, &str)] = &[
            ("budget 2024", r"Users\me\Documents\Budget 2024.xlsx"),
            ("2024 budget", r"Users\me\Documents\Budget 2024.xlsx"),
            ("budgte", r"Users\me\Documents\Budget 2024.xlsx"),
            ("annual report", r"Users\me\Documents\Annual_Report.pdf"),
            ("reciept", r"Users\me\Downloads\receipt-amazon.pdf"),
            ("projects folio", r"Users\me\Projects\folio"),
            ("folio readme", r"Users\me\Projects\folio\README.md"),
            ("folio main", r"Users\me\Projects\folio\src\main.rs"),
            ("other main", r"Users\me\Projects\other\src\main.rs"),
            ("folio", r"Users\me\Projects\folio"),
        ];
        for (q, want) in cases {
            let got = names(&ix, q);
            assert_eq!(got.first().map(String::as_str), Some(format!(r"C:\{want}").as_str()), "query {q:?} gave {got:#?}");
        }
    }

    #[test]
    fn words_in_parent_folders() {
        let ix = index_of(&[(r"Users\me\Projects\folio\src\main.rs", false), (r"Users\me\other\src\main.rs", false), (r"Users\me\folio\x", true)]);
        // Every word not in the name must start a word in some folder above it.
        assert_eq!(names(&ix, "folio main"), vec![r"C:\Users\me\Projects\folio\src\main.rs"]);
        assert_eq!(names(&ix, "proj src main"), vec![r"C:\Users\me\Projects\folio\src\main.rs"]);
        assert!(names(&ix, "olio main").is_empty(), "folder words match at a word start");
        // A name matching every word ranks above one helped by its folders.
        let ix = index_of(&[(r"Users\me\folio\notes.txt", false), (r"Users\me\b\folio notes.txt", false)]);
        assert_eq!(names(&ix, "folio notes")[0], r"C:\Users\me\b\folio notes.txt");
        // Explicit `a\b` words keep their meaning, and don't also search folders loosely.
        assert_eq!(names(&ix, r"folio\notes"), vec![r"C:\Users\me\folio\notes.txt"]);
    }

    #[test]
    fn each_word_needs_its_own_text() {
        let words = Plan::parse("re report").words;
        assert!(match_all("report.pdf", None, &words, false, None, false).is_none(), "`re` and `report` can't both be the same text");
        assert!(match_all("re-report.pdf", None, &words, false, None, false).is_some());
        assert!(match_all("prereport.pdf", None, &words, false, None, false).is_some(), "`re` found again later");
    }

    #[test]
    fn words_in_typed_order_rank_higher() {
        let words = Plan::parse("annual report").words;
        let score = |n: &str| match_all(n, None, &words, false, None, false).unwrap().1;
        assert!(score("Annual_Report.pdf") > score("annual 2024 report.pdf"), "side by side beats apart");
        assert!(score("annual 2024 report.pdf") > score("report-annual.pdf"), "in order beats reversed");
    }

    #[test]
    fn typos_match_loosely() {
        let w = |q: &str| Plan::parse(q).words;
        let m = |n: &str, q: &str| match_all(n, None, &w(q), true, None, true).map(|m| (m.0, m.2));
        assert_eq!(m("receipt.pdf", "reciept"), Some((Strength::Typo, vec![0..7])), "swapped letters");
        assert_eq!(m("my-budget.xlsx", "budgte").map(|r| r.0), Some(Strength::Typo));
        assert_eq!(m("Calculator", "calculater").map(|r| r.0), Some(Strength::Typo), "a wrong letter");
        assert_eq!(m("Calculator", "calcultor").map(|r| r.0), Some(Strength::Typo), "a missing letter");
        assert_eq!(m("Calculator", "calcullator").map(|r| r.0), Some(Strength::Typo), "an extra letter");
        assert_eq!(m("best.txt", "test").map(|r| r.0), None, "short words keep their first letter");
        assert_eq!(m("receipt.pdf", "rec").map(|r| r.0), Some(Strength::Prefix));
        assert!(match_all("receipt.pdf", None, &w("reciept"), false, None, false).is_none(), "only in the loose pass");
        assert!(!within_one(b"abcd", b"badc"));
        assert!(within_one(b"ABCD", b"abdc"));
    }

    #[test]
    fn recent_items_add_fading_points() {
        let now = 1_000_000_000;
        let mut recent = HashMap::new();
        recent.insert("file:c:\\a".to_string(), now);
        recent.insert("file:c:\\b".to_string(), now - 14 * 86_400);
        recent.insert("file:c:\\c".to_string(), now - 400 * 86_400);
        let u = Usage { recent: Arc::new(recent), ..Default::default() };
        let p = u.points("x", now);
        assert_eq!(p["file:c:\\a"], RECENT_POINTS as i32);
        assert_eq!(p["file:c:\\b"], RECENT_POINTS as i32 / 4, "halves every week");
        assert!(!p.contains_key("file:c:\\c"));
        // They add to Quickdraw's own launches.
        let mut u = u;
        u.launches.insert("file:c:\\a".into(), LaunchStat { count: 1, last: now });
        assert!(u.points("x", now)["file:c:\\a"] > RECENT_POINTS as i32);
    }

    #[test]
    fn pick_log_round_trip_and_stats() {
        let picks = parse_pick_log("100\t0\t12\tfile:c:\\a\tbudget 2024\n200\t3\t9\tapp:calc\tcalc\nbroken line\n");
        assert_eq!(picks.len(), 2);
        assert_eq!(picks[0], LoggedPick { when: 100, rank: 0, shown: 12, key: "file:c:\\a".into(), query: "budget 2024".into() });
        let mut s = RankStats::default();
        for r in [Some(0), Some(1), Some(3), None] {
            s.add(r);
        }
        assert_eq!((s.picks, s.top1, s.top3, s.missing), (4, 1, 2, 1));
        assert!((s.mrr() - (1.0 + 0.5 + 0.25) / 4.0).abs() < 1e-9);
    }

    // ---- the fast search gives exactly what the brute-force one does ---------------------

    /// A made-up index: `count` items named from common words in mixed case with separators,
    /// non-ASCII names and extensions; some hidden, folders nested.
    fn generated_index(count: usize, seed: u64) -> Index {
        const WORDS: &[&str] = &[
            "report", "Report", "budget", "main", "src", "notes", "Projects", "folio", "receipt", "Straße", "café", "node_modules",
            "README", "annual", "2024", "data", "test", "Users", "me", "Downloads", "backup", "old", "invoice", "résumé", "photo",
            "IMG", "final", "v2", "ÉCOLE", "\u{212A}elvin", "kelvin", "recipes", "AnnualReport",
        ];
        const SEPS: &[&str] = &[" ", "-", "_", "", "."];
        const EXTS: &[&str] = &["", ".txt", ".pdf", ".rs", ".md", ".xlsx", ".jpg", ".tmp"];
        let mut state = seed;
        let mut next = |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % n
        };
        let mut ix = Index::default();
        let root = ix.add_root(Path::new(r"C:\"));
        let mut dirs = vec![root];
        let now = now_secs() as u32;
        for _ in 0..count {
            let parent = dirs[next(dirs.len())];
            let mut name = String::new();
            for k in 0..1 + next(3) {
                if k > 0 {
                    name.push_str(SEPS[next(SEPS.len())]);
                }
                name.push_str(WORDS[next(WORDS.len())]);
            }
            let is_dir = next(4) == 0;
            if !is_dir {
                name.push_str(EXTS[next(EXTS.len())]);
            }
            let mut flags = if is_dir { F_DIR } else { 0 } | if name.is_ascii() { 0 } else { F_NON_ASCII };
            if next(10) == 0 {
                flags |= F_HIDDEN;
            }
            let i = ix.add(parent, &name, flags, now.saturating_sub(next(60) as u32 * 86_400));
            if is_dir && dirs.len() < 3000 {
                dirs.push(i);
            }
        }
        ix
    }

    const EQUIVALENCE_QUERIES: &[&str] = &[
        "r", "re", "rep", "repo", "report", "reports", "report pdf", "annual report", "report annual", "re report", "projects folio",
        "folio main", "proj src main", "budget 2024", "2024", "reciept", "recipt", "budgte", "dwnld", "rdme", "kelvin", "straße",
        "strasse", "café", "cafe", "résumé", "école", "ext:pdf", "type:folder", "report ext:pdf,txt", "type:folder budget", "*.rs",
        "rep*", "report *.pdf", r"projects\folio", r"src\main", "modified:week report", "img final", "final img v2",
        "notes old backup", "a b", "zz", "zzzz", "node_modules", "invoice photo data test", "e", "é", "annualreport", "anualreport",
    ];

    fn assert_same_results(ix: &Index, q: &str, ctx: &Context, cache: &mut SearchCache) {
        let points = ctx.usage.points(q, now_secs());
        let plan = Plan::parse(q);
        let fast = search_index(ix, &plan, ctx, &points, cache, &|| false).unwrap();
        let slow = search_index_brute_force(ix, &plan, ctx, &points);
        let key = |h: &Hit| (h.path.clone(), h.score, h.highlight.clone(), h.detail.clone());
        let (fast, slow): (Vec<_>, Vec<_>) = (fast.iter().map(key).collect(), slow.iter().map(key).collect());
        assert_eq!(fast, slow, "query {q:?}");
    }

    /// Usage for a few items, so points take part.
    fn ctx_with_usage(ix: &Index) -> Context {
        let mut usage = Usage::default();
        let now = now_secs();
        let mut recent = HashMap::new();
        for i in (1..ix.nodes.len() as u32).step_by(97) {
            let key = file_key(&ix.path(i));
            usage.launches.insert(key.clone(), LaunchStat { count: 3, last: now });
            usage.picks.push(Pick { query: "rep".into(), key: key.clone(), count: 1, last: now });
            recent.insert(key, now - 86_400);
        }
        usage.recent = Arc::new(recent);
        Context { home: Some(PathBuf::from(r"C:\Users")), usage: Arc::new(usage), ..Default::default() }
    }

    #[test]
    fn fast_search_matches_brute_force() {
        let ix = generated_index(4000, 7);
        for ctx in [ctx(), ctx_with_usage(&ix), Context { visibility: Visibility { hidden: true, protected: true }, ..ctx() }] {
            // A fresh cache per query, then one cache across all of them (narrowing).
            for q in EQUIVALENCE_QUERIES {
                assert_same_results(&ix, q, &ctx, &mut SearchCache::default());
            }
            let mut cache = SearchCache::default();
            for q in EQUIVALENCE_QUERIES {
                assert_same_results(&ix, q, &ctx, &mut cache);
            }
        }
    }

    #[test]
    fn fast_search_matches_brute_force_while_typing_on_a_large_index() {
        // Big enough for the multi-threaded paths and for the best-results cut to prune.
        let ix = generated_index(70_000, 11);
        let ctx = ctx_with_usage(&ix);
        let mut cache = SearchCache::default();
        for q in ["annual report", "projects folio", "reciept", "budget 2024 ext:xlsx", "kelvin notes", "re report", "*.pdf"] {
            for end in (1..=q.len()).filter(|&e| q.is_char_boundary(e)) {
                assert_same_results(&ix, &q[..end], &ctx, &mut cache);
            }
        }
    }

    #[test]
    fn fast_search_follows_index_changes() {
        let mut ix = generated_index(3000, 3);
        let ctx = ctx();
        let mut cache = SearchCache::default();
        assert_same_results(&ix, "rep", &ctx, &mut cache);
        // New names (the cached matches only cover older ones) and new items with old names.
        let root = ix.roots()[0];
        ix.add(root, "brand-new REPORT 2031.pdf", 0, 0);
        ix.add(root, "main.rs", 0, 0);
        assert_same_results(&ix, "repo", &ctx, &mut cache);
        assert_same_results(&ix, "repor", &ctx, &mut cache);
        // A case-only rename in place, and deletions.
        let i = (1..ix.nodes.len() as u32).find(|&i| ix.name(i).eq_ignore_ascii_case("report.pdf")).unwrap();
        ix.set_name(i, "REPORT.pdf");
        assert_same_results(&ix, "report", &ctx, &mut cache);
        let gone: Vec<u32> = (1..ix.nodes.len() as u32).filter(|i| ix.name(*i).contains("budget")).take(20).collect();
        ix.delete(&gone);
        assert_same_results(&ix, "budget", &ctx, &mut cache);
        // A compacted index is a new table: nothing cached is reused.
        ix.compact();
        assert_same_results(&ix, "budget 2", &ctx, &mut cache);
        assert_same_results(&ix, "budget 20", &ctx, &mut cache);
    }

    #[test]
    fn letter_masks_ignore_case_and_fold_non_ascii() {
        use crate::index::char_mask;
        let ix = index_of(&[(r"x\Report-2024.PDF", false), ("x\\\u{212A}elvin.txt", false)]);
        let id = |n: &str| ix.nodes.iter().find(|x| ix.names.get(x.name) == n).unwrap().name;
        assert_eq!(ix.names.mask(id("Report-2024.PDF")), char_mask(b"report-2024.pdf"));
        assert_eq!(ix.names.low_name(id("Report-2024.PDF")), b"report-2024.pdf");
        // The Kelvin sign lower-cases to an ASCII `k`, which fuzzy matching sees.
        assert_ne!(ix.names.mask(id("\u{212A}elvin.txt")) & char_mask(b"k"), 0);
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
    let mut cache = SearchCache::default();
    let t = Instant::now();
    search_index(&ix, &Plan::parse("x"), &ctx, &points, &mut cache, &|| false).unwrap();
    println!("first search (groups items by name) {:?}", t.elapsed());
    let key = |h: &Hit| (h.path.clone(), h.score, h.highlight.clone());
    let queries = [
        "a", "report", "notes ext:txt", "chrome", r"src\main.rs", "dwnld", "src main", "windows system32 notepad", "a b", "reciept",
        "program files chrome", "ext:pdf", "*.dll",
    ];
    for q in queries {
        let plan = Plan::parse(q);
        cache.last = None;
        let t = Instant::now();
        let hits = search_index(&ix, &plan, &ctx, &points, &mut cache, &|| false).unwrap();
        let fast = t.elapsed();
        let t = Instant::now();
        let slow = search_index_brute_force(&ix, &plan, &ctx, &points);
        let brute = t.elapsed();
        assert_eq!(hits.iter().map(key).collect::<Vec<_>>(), slow.iter().map(key).collect::<Vec<_>>(), "query {q:?}");
        println!("{q:>24}: {:>3} hits in {fast:>8.1?} (brute force {brute:>8.1?})  first: {:?}", hits.len(), hits.first().map(|h| h.path.clone()));
    }
    // Typing letter by letter: each keystroke narrows the last one's matches.
    for q in ["annual report", "program files", "reciept", "windows notepad"] {
        cache.last = None;
        let mut times = Vec::new();
        for end in 1..=q.len() {
            let plan = Plan::parse(&q[..end]);
            let t = Instant::now();
            let hits = search_index(&ix, &plan, &ctx, &points, &mut cache, &|| false).unwrap();
            times.push(format!("{:.1}", t.elapsed().as_secs_f64() * 1000.0));
            assert_eq!(
                hits.iter().map(key).collect::<Vec<_>>(),
                search_index_brute_force(&ix, &plan, &ctx, &points).iter().map(key).collect::<Vec<_>>(),
                "query {:?}",
                &q[..end]
            );
        }
        println!("typing {q:?}: {} ms", times.join(" "));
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

/// Measures ranking against real use: replays the pick log (`quickdraw-picks.tsv` next to the
/// index; set `FOLIO_CONFIG_DIR` for a dev copy) on the saved index with today's ranking and
/// no usage points, so it scores matching and ranking alone. Run it before and after a
/// ranking change and compare:
/// `cargo test --release replay_pick_log -- --ignored --nocapture`.
#[cfg(test)]
#[test]
#[ignore]
fn replay_pick_log() {
    let log = pick_log_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let picks: Vec<LoggedPick> = parse_pick_log(&log).into_iter().filter(|p| p.key.starts_with("file:") && !p.query.is_empty()).collect();
    if picks.is_empty() {
        println!("no file picks logged yet at {:?}", pick_log_path());
        return;
    }
    let ix = Index::load(&crate::index::index_path().unwrap()).expect("no saved index");
    let ctx = Context { home: dirs::home_dir(), ..Default::default() };
    let none = HashMap::new();
    let (mut then, mut now) = (RankStats::default(), RankStats::default());
    let mut cache = SearchCache::default();
    let mut misses = Vec::new();
    for p in &picks {
        then.add(Some(p.rank));
        let hits = search_index(&ix, &Plan::parse(&p.query), &ctx, &none, &mut cache, &|| false).unwrap();
        let rank = hits.iter().position(|h| h.key() == p.key);
        now.add(rank);
        if rank != Some(0) {
            misses.push(format!("{:>9}  {:<30} {}", rank.map_or("-".into(), |r| format!("#{}", r + 1)), p.query, &p.key[5..]));
        }
    }
    println!("as shown (with usage): {then}");
    println!("replayed (no usage):   {now}");
    println!("not first when replayed:");
    for m in misses.iter().rev().take(40) {
        println!("{m}");
    }
}
