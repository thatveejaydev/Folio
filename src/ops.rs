//! Background file operations: copy, move, recycle and permanent delete.
//!
//! Each operation runs on its own thread and publishes a [`Status`] the UI polls. Name
//! collisions pause the worker until the UI answers (Replace / Keep both / Skip, optionally
//! for all remaining conflicts) — at the top level *and* for every item inside merged folders.
//!
//! Safety rules:
//! - Copies are written to a staging file next to the target and only then committed with a
//!   single rename. A cancelled or failed copy never touches an existing file, and a target
//!   that appears concurrently is never overwritten unless the user chose Replace.
//! - Same-volume moves and replacements are single atomic renames; a failure leaves both
//!   the source and the existing destination intact.
//! - Links and junctions are never followed: inside a source tree they're skipped (or moved
//!   as links on the same volume), and nothing is ever written through a destination link.
//! - A move that has to copy only deletes source files it actually copied and that didn't
//!   change meanwhile; folders are removed only when they ended up empty.
//!
//! Every top-level item ends with its own [`Outcome`]; problems inside folders are listed
//! in [`Status::details`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::fs;
use crate::win;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Copy,
    Move,
    Recycle,
    DeletePermanently,
    /// Reverses a finished copy / move using its recorded [`Effect`]s.
    Undo,
}

impl Kind {
    pub fn verb(self) -> &'static str {
        match self {
            Kind::Copy => "Copying",
            Kind::Move => "Moving",
            Kind::Recycle => "Recycling",
            Kind::DeletePermanently => "Permanently deleting",
            Kind::Undo => "Undoing",
        }
    }
    pub fn past(self) -> &'static str {
        match self {
            Kind::Copy => "Copied",
            Kind::Move => "Moved",
            Kind::Recycle => "Moved to Recycle Bin",
            Kind::DeletePermanently => "Permanently deleted",
            Kind::Undo => "Undid",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Replace,
    KeepBoth,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Outcome {
    Done,
    /// Some of the item was handled; the message says what wasn't.
    Partial(String),
    Skipped(String),
    Failed(String),
    Cancelled,
}

impl Outcome {
    pub fn is_problem(&self) -> bool {
        !matches!(self, Outcome::Done)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ItemResult {
    pub source: PathBuf,
    pub target: Option<PathBuf>,
    pub outcome: Outcome,
    #[serde(default)]
    pub source_is_dir: bool,
    /// Apps that had the item (or files inside it) open when it failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holders: Vec<win::LockHolder>,
}

#[derive(Clone, Debug)]
pub struct Conflict {
    pub source: PathBuf,
    pub target: PathBuf,
    pub source_is_dir: bool,
    pub target_is_dir: bool,
    pub source_stat: (Option<u64>, Option<SystemTime>),
    pub target_stat: (Option<u64>, Option<SystemTime>),
    /// Conflicts may still follow this one (offer "apply to all").
    pub more_items: bool,
}

/// Content summary used to notice edits made after an operation.
fn conflict_stat(md: &std::fs::Metadata, is_dir: bool) -> (Option<u64>, Option<SystemTime>) {
    ((!is_dir).then(|| md.len()), md.modified().ok())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fingerprint {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub newest: Option<SystemTime>,
}

/// What identifies an item an operation produced: its file ID (when the file system has
/// stable IDs) and, where needed, a content fingerprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub id: Option<(u32, u64)>,
    pub fp: Option<Fingerprint>,
}

/// One precise, reversible (or explicitly irreversible) change made by a copy / move.
/// Only items the operation itself created or moved are listed; existing folders that
/// were merged into are never treated as created.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// A copy created `path`; nothing was there before.
    Created { path: PathBuf, stamp: Stamp },
    /// A copy overwrote the existing file at `path` (user chose Replace). The earlier
    /// content is gone, so this can't be undone.
    Overwrote { path: PathBuf },
    /// An item moved from `from` to `to`. `replaced`: it overwrote an existing file there.
    Moved { from: PathBuf, to: PathBuf, stamp: Stamp, replaced: bool },
    /// The source folder `from` was merged into the existing folder `to` (its children are
    /// listed separately); `from` was removed if it ended up empty.
    MergedDir { from: PathBuf, to: PathBuf },
    /// Something that can't be reversed safely (e.g. an item only partly moved).
    Unsupported { path: PathBuf, reason: String },
}

impl Effect {
    /// Whether undo can do something for this effect.
    pub fn reversible(&self) -> bool {
        matches!(self, Effect::Created { .. } | Effect::Moved { .. })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub preparing: bool,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub total_items: usize,
    pub done_items: usize,
    pub current: String,
    pub conflict: Option<Conflict>,
    /// One result per top-level item.
    pub results: Vec<ItemResult>,
    /// Problems with items inside folders (skipped, failed, kept).
    pub details: Vec<ItemResult>,
    /// Precise changes made (copies and moves), in order, for undo.
    pub effects: Vec<Effect>,
    pub finished: bool,
    /// "Which app has it open" lookups done so far (capped per operation).
    pub lock_lookups: usize,
}

impl Status {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes > 0 {
            (self.done_bytes as f64 / self.total_bytes as f64).min(1.0) as f32
        } else if self.total_items > 0 {
            self.done_items as f32 / self.total_items as f32
        } else {
            0.0
        }
    }
    pub fn count(&self, f: impl Fn(&Outcome) -> bool) -> usize {
        self.results.iter().filter(|r| f(&r.outcome)).count()
    }
}

/// Handle the UI keeps for a running/finished operation.
pub struct Operation {
    pub id: u64,
    pub kind: Kind,
    pub dest: Option<PathBuf>,
    pub sources: Vec<PathBuf>,
    pub status: Arc<Mutex<Status>>,
    cancel: Arc<AtomicBool>,
    answers: mpsc::Sender<Option<(Resolution, bool)>>,
}

impl Operation {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.answers.send(None);
    }
    pub fn answer(&self, resolution: Resolution, apply_to_all: bool) {
        let _ = self.answers.send(Some((resolution, apply_to_all)));
    }
    pub fn snapshot(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
    pub fn label(&self) -> String {
        let n = self.sources.len();
        let what = if n == 1 {
            format!("\"{}\"", self.sources[0].file_name().map(|s| s.to_string_lossy()).unwrap_or_default())
        } else {
            format!("{n} items")
        };
        match &self.dest {
            Some(d) => format!(
                "{} {what} to {}",
                self.kind.verb(),
                d.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| d.display().to_string())
            ),
            None => format!("{} {what}", self.kind.verb()),
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static STAGING: AtomicU64 = AtomicU64::new(1);

/// Starts an undo of `effects` (from a finished copy / move) on a background thread.
pub fn start_undo(effects: Vec<Effect>) -> Operation {
    let sources: Vec<PathBuf> = effects
        .iter()
        .filter_map(|e| match e {
            Effect::Created { path, .. } | Effect::Overwrote { path } | Effect::Unsupported { path, .. } => Some(path.clone()),
            Effect::Moved { to, .. } => Some(to.clone()),
            Effect::MergedDir { .. } => None,
        })
        .collect();
    let status = Arc::new(Mutex::new(Status { preparing: false, total_items: sources.len(), ..Default::default() }));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let op = Operation {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        kind: Kind::Undo,
        dest: None,
        sources,
        status: status.clone(),
        cancel: cancel.clone(),
        answers: tx,
    };
    std::thread::spawn(move || {
        win::com_init_thread();
        let mut ctx = Ctx { status: status.clone(), cancel, policy: None, ask: Asker::Channel(rx) };
        run_undo(&effects, &mut ctx, &recycle_for_undo);
        status.lock().unwrap().finished = true;
    });
    op
}

fn recycle_for_undo(p: &Path) -> Result<(), String> {
    if !win::recycle_supported(p) {
        return Err("This location has no Recycle Bin, so Folio won't delete the copy automatically. Delete it yourself if you don't need it.".into());
    }
    win::recycle(p)
}

/// Starts an operation on a background thread.
pub fn start(kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Operation {
    let status = Arc::new(Mutex::new(Status { preparing: true, total_items: sources.len(), ..Default::default() }));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let op = Operation {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        kind,
        dest: dest.clone(),
        sources: sources.clone(),
        status: status.clone(),
        cancel: cancel.clone(),
        answers: tx,
    };
    std::thread::spawn(move || {
        win::com_init_thread();
        let mut ctx = Ctx { status: status.clone(), cancel, policy: None, ask: Asker::Channel(rx) };
        run(kind, &sources, dest.as_deref(), &mut ctx);
        status.lock().unwrap().finished = true;
    });
    op
}

enum Asker {
    Channel(mpsc::Receiver<Option<(Resolution, bool)>>),
    #[cfg(test)]
    Fixed(Resolution),
}

struct Ctx {
    status: Arc<Mutex<Status>>,
    cancel: Arc<AtomicBool>,
    /// Answer chosen with "apply to all".
    policy: Option<Resolution>,
    ask: Asker,
}

impl Ctx {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn resolve(&mut self, conflict: Conflict) -> Option<Resolution> {
        if let Some(p) = self.policy {
            return Some(p);
        }
        match &self.ask {
            #[cfg(test)]
            Asker::Fixed(r) => Some(*r),
            Asker::Channel(rx) => {
                // Drop stale answers (e.g. a cancel sent before the conflict appeared).
                while let Ok(stale) = rx.try_recv() {
                    if stale.is_none() {
                        self.cancel.store(true, Ordering::Relaxed);
                        return None;
                    }
                }
                self.status.lock().unwrap().conflict = Some(conflict);
                let answer = rx.recv().ok().flatten();
                self.status.lock().unwrap().conflict = None;
                match answer {
                    Some((r, all)) => {
                        if all {
                            self.policy = Some(r);
                        }
                        Some(r)
                    }
                    None => {
                        self.cancel.store(true, Ordering::Relaxed);
                        None
                    }
                }
            }
        }
    }

    fn set_current(&self, p: &Path) {
        self.status.lock().unwrap().current = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    }

    fn push(&self, source: &Path, target: Option<PathBuf>, outcome: Outcome) {
        let (outcome, holders) = self.find_holders(source, target.as_deref(), outcome);
        let source_is_dir = source.symlink_metadata().map(|md| md.is_dir()).unwrap_or_else(|_| {
            outcome == Outcome::Done && target.as_deref().is_some_and(|p| p.symlink_metadata().is_ok_and(|md| md.is_dir()))
        });
        let mut s = self.status.lock().unwrap();
        s.done_items += 1;
        s.results.push(ItemResult { source: source.to_path_buf(), target, outcome, source_is_dir, holders });
    }

    /// For a failure that looks like a file in use (or access denied, which deleting a
    /// running program gives), asks Windows which apps have it open and names them.
    fn find_holders(&self, source: &Path, target: Option<&Path>, outcome: Outcome) -> (Outcome, Vec<win::LockHolder>) {
        let in_use = |m: &str| m.contains(IN_USE) || m.contains(ACCESS_DENIED);
        let suspect = match &outcome {
            Outcome::Failed(m) | Outcome::Partial(m) => in_use(m),
            _ => false,
        };
        if !suspect {
            return (outcome, Vec::new());
        }
        {
            let mut s = self.status.lock().unwrap();
            if s.lock_lookups >= MAX_LOCK_LOOKUPS {
                return (outcome, Vec::new());
            }
            s.lock_lookups += 1;
        }
        let mut files = files_under(source, MAX_LOCK_FILES);
        if let Some(t) = target {
            files.extend(files_under(t, MAX_LOCK_FILES / 4));
        }
        let holders = win::lock_holders(&files);
        (with_holders(outcome, &holders), holders)
    }

    fn effect(&self, e: Effect) {
        self.status.lock().unwrap().effects.push(e);
    }

    /// Records a finished fresh item (nothing was at `dst` before) for undo.
    fn record_fresh(&self, kind: Kind, src: &Path, dst: &Path) {
        if dst.symlink_metadata().is_err() {
            return;
        }
        match kind {
            Kind::Copy => self.effect(Effect::Created { path: dst.to_path_buf(), stamp: stamp(dst, true) }),
            Kind::Move if src.symlink_metadata().is_err() => {
                self.effect(Effect::Moved { from: src.to_path_buf(), to: dst.to_path_buf(), stamp: stamp(dst, false), replaced: false })
            }
            Kind::Move => self.effect(Effect::Unsupported {
                path: dst.to_path_buf(),
                reason: "Only part of it was moved (the original still has items), so undo won't move it back automatically.".into(),
            }),
            _ => {}
        }
    }

    /// Records a file that replaced an existing one.
    fn record_replaced(&self, kind: Kind, src: &Path, dst: &Path) {
        match kind {
            Kind::Copy => self.effect(Effect::Overwrote { path: dst.to_path_buf() }),
            Kind::Move if src.symlink_metadata().is_err() => {
                self.effect(Effect::Moved { from: src.to_path_buf(), to: dst.to_path_buf(), stamp: stamp(dst, false), replaced: true })
            }
            Kind::Move => self.effect(Effect::Unsupported {
                path: dst.to_path_buf(),
                reason: "It replaced an existing file but the original was kept, so undo can't reverse it.".into(),
            }),
            _ => {}
        }
    }

    fn detail(&self, source: &Path, target: Option<&Path>, outcome: Outcome) {
        let (outcome, holders) = self.find_holders(source, target, outcome);
        let source_is_dir = source.symlink_metadata().is_ok_and(|md| md.is_dir());
        self.status.lock().unwrap().details.push(ItemResult {
            source: source.to_path_buf(),
            target: target.map(Path::to_path_buf),
            outcome,
            source_is_dir,
            holders,
        });
    }
}

fn run(kind: Kind, sources: &[PathBuf], dest: Option<&Path>, ctx: &mut Ctx) {
    // Byte progress only when data is really copied; same-volume moves are renames.
    let copies_data = match (kind, dest) {
        (Kind::Copy, _) => true,
        (Kind::Move, Some(d)) => sources.iter().any(|s| !same_volume(s, d)),
        _ => false,
    };
    if copies_data {
        let cancel = ctx.cancel.clone();
        let total: u64 = sources.iter().map(|s| fs::tree_stats(s, &cancel).bytes).sum();
        ctx.status.lock().unwrap().total_bytes = total;
    }
    ctx.status.lock().unwrap().preparing = false;

    for (i, source) in sources.iter().enumerate() {
        if ctx.cancelled() {
            ctx.push(source, None, Outcome::Cancelled);
            continue;
        }
        ctx.set_current(source);
        let more = i + 1 < sources.len();
        match kind {
            Kind::Copy | Kind::Move => {
                let dest = dest.expect("copy/move needs a destination");
                let (target, outcome) = transfer(kind, source, dest, more, ctx);
                ctx.push(source, target, outcome);
            }
            Kind::Recycle => {
                let outcome = if source.symlink_metadata().is_err() {
                    Outcome::Failed("The item no longer exists.".into())
                } else if !win::recycle_supported(source) {
                    Outcome::Failed(
                        "This location has no Recycle Bin. Nothing was deleted; use Delete permanently (Shift+Delete) if you're sure."
                            .into(),
                    )
                } else {
                    match win::recycle(source) {
                        Ok(()) => Outcome::Done,
                        Err(e) if e == "Cancelled." => Outcome::Cancelled,
                        Err(e) => Outcome::Failed(e),
                    }
                };
                ctx.push(source, None, outcome);
            }
            Kind::Undo => ctx.push(source, None, Outcome::Failed("Use start_undo for undo operations.".into())),
            Kind::DeletePermanently => {
                let mut deleted = 0usize;
                let cancel = ctx.cancel.clone();
                let outcome = match delete_tree(source, &cancel, &mut deleted) {
                    Ok(()) => Outcome::Done,
                    Err(DeleteStop::Cancelled) if deleted > 0 => Outcome::Partial(format!(
                        "Stopped after permanently deleting {deleted} item{} inside; the rest is still there.",
                        if deleted == 1 { "" } else { "s" }
                    )),
                    Err(DeleteStop::Cancelled) => Outcome::Cancelled,
                    Err(DeleteStop::Failed(e)) if deleted > 0 => {
                        Outcome::Partial(format!("{deleted} item(s) inside were deleted, then: {e}"))
                    }
                    Err(DeleteStop::Failed(e)) => Outcome::Failed(e),
                };
                ctx.push(source, None, outcome);
            }
        }
    }
}

pub const IN_USE: &str = "The item is open in another program.";
const ACCESS_DENIED: &str = "Access denied.";
/// Most "which app has it open" lookups per operation (each may list a folder's files).
const MAX_LOCK_LOOKUPS: usize = 20;
/// Most files registered per lookup.
const MAX_LOCK_FILES: usize = 2000;

/// Files at `p`: the file itself, or up to `max` files inside a folder. Links and
/// junctions are never followed.
fn files_under(p: &Path, max: usize) -> Vec<PathBuf> {
    let Ok(md) = p.symlink_metadata() else { return Vec::new() };
    if !md.is_dir() || is_link(&md) {
        return vec![p.to_path_buf()];
    }
    let mut out = Vec::new();
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if out.len() >= max {
                return out;
            }
            let Ok(md) = e.path().symlink_metadata() else { continue };
            if md.is_dir() && !is_link(&md) {
                stack.push(e.path());
            } else if !md.is_dir() {
                out.push(e.path());
            }
        }
    }
    out
}

/// Names the apps in the outcome's message: "open in another program" becomes
/// "open in Microsoft Word", and an access-denied failure says which app holds it.
fn with_holders(outcome: Outcome, holders: &[win::LockHolder]) -> Outcome {
    if holders.is_empty() {
        return outcome;
    }
    let names = holders.iter().map(|h| h.name.as_str()).collect::<Vec<_>>().join(", ");
    let fix = |m: String| {
        if m.contains(IN_USE) {
            m.replace(IN_USE, &format!("It's open in {names}."))
        } else {
            format!("{m} It's open in {names}.")
        }
    };
    match outcome {
        Outcome::Failed(m) => Outcome::Failed(fix(m)),
        Outcome::Partial(m) => Outcome::Partial(fix(m)),
        o => o,
    }
}

fn io_msg(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(5) => ACCESS_DENIED.into(),
        Some(32) | Some(33) => IN_USE.into(),
        Some(80) | Some(183) => "An item with this name appeared at the destination.".into(),
        Some(112) => "There isn't enough space on the destination drive.".into(),
        Some(1235) => "Cancelled.".into(),
        _ => match e.kind() {
            std::io::ErrorKind::NotFound => "The item no longer exists.".into(),
            std::io::ErrorKind::PermissionDenied => "Access denied.".into(),
            std::io::ErrorKind::AlreadyExists => "An item with this name appeared at the destination.".into(),
            _ => {
                let s = e.to_string();
                s.split(" (os error").next().unwrap_or(&s).to_string()
            }
        },
    }
}

fn is_cancel(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(1235) || e.kind() == std::io::ErrorKind::Interrupted
}

fn same_volume(a: &Path, b: &Path) -> bool {
    fs::volume_root(a) == fs::volume_root(b)
}

/// A link or junction (never followed, never written through).
fn is_link(md: &std::fs::Metadata) -> bool {
    md.file_type().is_symlink() || fs::attributes(md) & fs::ATTR_REPARSE != 0
}


#[derive(Debug)]
enum Stop {
    Cancelled,
    Failed(String),
}

/// Counts what happened inside one top-level item.
#[derive(Default)]
struct Tally {
    done: usize,
    issues: usize,
}

/// Copies or moves one top-level item into `dest`, resolving conflicts.
fn transfer(kind: Kind, source: &Path, dest: &Path, more: bool, ctx: &mut Ctx) -> (Option<PathBuf>, Outcome) {
    let Ok(src_md) = source.symlink_metadata() else {
        return (None, Outcome::Failed("The item no longer exists.".into()));
    };
    let src_is_dir = src_md.is_dir() && !is_link(&src_md);
    let Some(name) = source.file_name() else {
        return (None, Outcome::Failed("Drives and roots can't be copied or moved as items.".into()));
    };
    if !dest.is_dir() {
        return (None, Outcome::Failed("The destination folder doesn't exist.".into()));
    }
    if src_is_dir && fs::is_within(dest, source) {
        return (None, Outcome::Failed("The destination folder is inside the source folder.".into()));
    }
    let same_folder = source.parent().is_some_and(|p| fs::same_path(p, dest));
    if kind == Kind::Move && same_folder {
        return (Some(source.to_path_buf()), Outcome::Skipped("It's already in this folder.".into()));
    }
    let mut target = dest.join(name);
    let mut overwrite = false;
    if same_folder {
        // Copying into its own folder makes "name - Copy".
        target = dest.join(fs::copy_name(dest, &name.to_string_lossy(), src_is_dir));
    } else if let Ok(tmd) = target.symlink_metadata() {
        let target_is_dir = tmd.is_dir() && !is_link(&tmd);
        let conflict = Conflict {
            source: source.to_path_buf(),
            target: target.clone(),
            source_is_dir: src_is_dir,
            target_is_dir,
            source_stat: conflict_stat(&src_md, src_is_dir),
            target_stat: conflict_stat(&tmd, target_is_dir),
            more_items: more || src_is_dir,
        };
        match ctx.resolve(conflict) {
            None => return (None, Outcome::Cancelled),
            Some(Resolution::Skip) => {
                return (Some(target), Outcome::Skipped("An item with this name already exists.".into()));
            }
            Some(Resolution::KeepBoth) => {
                target = dest.join(fs::unique_name(dest, &name.to_string_lossy(), src_is_dir));
            }
            Some(Resolution::Replace) => {
                if is_link(&tmd) {
                    return (
                        Some(target),
                        Outcome::Failed("The existing item is a link or junction; Folio won't replace or write through it.".into()),
                    );
                }
                if src_is_dir != target_is_dir {
                    let msg = if src_is_dir { "Can't replace a file with a folder." } else { "Can't replace a folder with a file." };
                    return (Some(target), Outcome::Failed(msg.into()));
                }
                overwrite = true;
            }
        }
    }

    let mut tally = Tally::default();
    let result = node(kind, source, &target, overwrite, true, true, ctx, &mut tally);
    let outcome = match result {
        Err(Stop::Cancelled) if tally.done > 0 => Outcome::Partial(format!(
            "Cancelled. {} item{} {} before cancelling and {} kept.",
            tally.done,
            if tally.done == 1 { "" } else { "s" },
            if kind == Kind::Move { "were moved" } else { "were copied" },
            if tally.done == 1 { "was" } else { "were" }
        )),
        Err(Stop::Cancelled) => Outcome::Cancelled,
        Err(Stop::Failed(e)) if tally.done > 0 => Outcome::Partial(e),
        Err(Stop::Failed(e)) => Outcome::Failed(e),
        Ok(()) if tally.issues == 0 => Outcome::Done,
        Ok(()) => Outcome::Partial(format!(
            "{} item{} inside {} skipped, failed or left in place — see Details.",
            tally.issues,
            if tally.issues == 1 { "" } else { "s" },
            if tally.issues == 1 { "was" } else { "were" }
        )),
    };
    (Some(target), outcome)
}

/// Transfers one file or folder to `dst`. `overwrite` means the user chose Replace for an
/// existing `dst` (a file to replace or a folder to merge into). `record`: add undo
/// [`Effect`]s for this item (false inside a freshly created folder, which is covered by
/// the folder's own effect).
#[allow(clippy::too_many_arguments)]
fn node(kind: Kind, src: &Path, dst: &Path, overwrite: bool, top: bool, record: bool, ctx: &mut Ctx, tally: &mut Tally) -> Result<(), Stop> {
    if ctx.cancelled() {
        return Err(Stop::Cancelled);
    }
    let md = src.symlink_metadata().map_err(|e| Stop::Failed(io_msg(&e)))?;
    let fail_child = |ctx: &Ctx, tally: &mut Tally, msg: String| -> Result<(), Stop> {
        if top {
            return Err(Stop::Failed(msg));
        }
        tally.issues += 1;
        ctx.detail(src, Some(dst), Outcome::Failed(msg));
        Ok(())
    };

    // Links and junctions are never followed.
    if is_link(&md) {
        if kind == Kind::Move && same_volume(src, dst) && dst.symlink_metadata().is_err() {
            return match std::fs::rename(src, dst) {
                Ok(()) => {
                    tally.done += 1;
                    if record {
                        ctx.record_fresh(kind, src, dst);
                    }
                    Ok(())
                }
                Err(e) => fail_child(ctx, tally, io_msg(&e)),
            };
        }
        tally.issues += 1;
        ctx.detail(src, Some(dst), Outcome::Skipped("Links and junctions aren't copied (their targets are left alone).".into()));
        return Ok(());
    }

    if md.is_dir() {
        let merging = match dst.symlink_metadata() {
            Ok(dmd) if is_link(&dmd) => {
                return fail_child(ctx, tally, "The destination is a link or junction; nothing was written through it.".into());
            }
            Ok(dmd) if !dmd.is_dir() => {
                return fail_child(ctx, tally, "A file with this name is in the way.".into());
            }
            Ok(_) => true, // merge into the existing folder
            Err(_) => {
                if kind == Kind::Move && same_volume(src, dst) {
                    match std::fs::rename(src, dst) {
                        Ok(()) => {
                            tally.done += 1;
                            if record {
                                ctx.record_fresh(kind, src, dst);
                            }
                            return Ok(());
                        }
                        Err(e) if e.raw_os_error() == Some(17) => {} // different device: copy instead
                        Err(e) => return fail_child(ctx, tally, io_msg(&e)),
                    }
                }
                match std::fs::create_dir(dst) {
                    Ok(()) => {}
                    // Something appeared meanwhile: never merge into it unasked.
                    Err(e) => return fail_child(ctx, tally, io_msg(&e)),
                }
                false
            }
        };
        let _ = overwrite; // folders always merge once the user agreed to Replace
        if merging && record {
            ctx.effect(Effect::MergedDir { from: src.to_path_buf(), to: dst.to_path_buf() });
        }
        // Inside a folder we created, the folder's own effect covers everything.
        let child_record = record && merging;
        let result = merge_children(kind, src, dst, child_record, ctx, tally, &fail_child);
        if kind == Kind::Move && result.is_ok() {
            // Only an emptied folder is removed; new or kept items stay with it.
            if std::fs::remove_dir(src).is_err() && src.exists() {
                tally.issues += 1;
                ctx.detail(src, Some(dst), Outcome::Partial("The original folder was kept because it still contains items.".into()));
            }
        }
        if !merging && record {
            // Recorded even after a cancel / failure: a partial copy is still ours.
            ctx.record_fresh(kind, src, dst);
        }
        return result;
    }

    // ---- a file ----
    ctx.set_current(src);
    if kind == Kind::Move && same_volume(src, dst) {
        if overwrite {
            clear_readonly(dst);
        }
        let r = match win::move_file(src, dst, overwrite) {
            Ok(()) => {
                tally.done += 1;
                ctx.status.lock().unwrap().done_bytes += md.len();
                Ok(true)
            }
            Err(e) if e.raw_os_error() == Some(17) => copy_then_commit(kind, src, dst, &md, overwrite, top, ctx, tally),
            Err(e) => fail_child(ctx, tally, io_msg(&e)).map(|_| false),
        };
        return finish_file(kind, src, dst, overwrite, record, ctx, r);
    }
    let r = copy_then_commit(kind, src, dst, &md, overwrite, top, ctx, tally);
    finish_file(kind, src, dst, overwrite, record, ctx, r)
}

/// Records the undo effect of a committed file.
fn finish_file(kind: Kind, src: &Path, dst: &Path, overwrite: bool, record: bool, ctx: &Ctx, r: Result<bool, Stop>) -> Result<(), Stop> {
    let committed = r?;
    if committed && record {
        if overwrite { ctx.record_replaced(kind, src, dst) } else { ctx.record_fresh(kind, src, dst) }
    }
    Ok(())
}

/// Transfers the children of folder `src` into folder `dst` (which exists), asking about
/// name collisions.
fn merge_children(
    kind: Kind,
    src: &Path,
    dst: &Path,
    record: bool,
    ctx: &mut Ctx,
    tally: &mut Tally,
    fail_child: &dyn Fn(&Ctx, &mut Tally, String) -> Result<(), Stop>,
) -> Result<(), Stop> {
    // Snapshot the children now; anything added later stays in the source.
    let children: Vec<std::fs::DirEntry> = match std::fs::read_dir(src) {
        Ok(rd) => rd.flatten().collect(),
        Err(e) => return fail_child(ctx, tally, io_msg(&e)),
    };
    for child in children {
        if ctx.cancelled() {
            return Err(Stop::Cancelled);
        }
        let child_src = child.path();
        let mut child_dst = dst.join(child.file_name());
        let mut child_overwrite = false;
        if let Ok(cmd) = child_dst.symlink_metadata() {
            let child_src_md = match child_src.symlink_metadata() {
                Ok(m) => m,
                Err(_) => continue, // vanished meanwhile
            };
            let src_dir = child_src_md.is_dir() && !is_link(&child_src_md);
            let dst_dir = cmd.is_dir() && !is_link(&cmd);
            if !(src_dir && dst_dir) {
                let conflict = Conflict {
                    source: child_src.clone(),
                    target: child_dst.clone(),
                    source_is_dir: src_dir,
                    target_is_dir: dst_dir,
                    source_stat: conflict_stat(&child_src_md, src_dir),
                    target_stat: conflict_stat(&cmd, dst_dir),
                    more_items: true,
                };
                match ctx.resolve(conflict) {
                    None => return Err(Stop::Cancelled),
                    Some(Resolution::Skip) => {
                        tally.issues += 1;
                        ctx.detail(&child_src, Some(&child_dst), Outcome::Skipped("An item with this name already exists.".into()));
                        continue;
                    }
                    Some(Resolution::KeepBoth) => {
                        child_dst = dst.join(fs::unique_name(dst, &child.file_name().to_string_lossy(), src_dir));
                    }
                    Some(Resolution::Replace) => {
                        if is_link(&cmd) {
                            tally.issues += 1;
                            ctx.detail(
                                &child_src,
                                Some(&child_dst),
                                Outcome::Failed("The existing item is a link or junction; it wasn't replaced.".into()),
                            );
                            continue;
                        }
                        if src_dir != dst_dir {
                            tally.issues += 1;
                            let msg = if src_dir { "Can't replace a file with a folder." } else { "Can't replace a folder with a file." };
                            ctx.detail(&child_src, Some(&child_dst), Outcome::Failed(msg.into()));
                            continue;
                        }
                        child_overwrite = true;
                    }
                }
            }
        }
        node(kind, &child_src, &child_dst, child_overwrite, false, record, ctx, tally)?;
    }
    Ok(())
}

fn staging_path(dst: &Path) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let n = STAGING.fetch_add(1, Ordering::Relaxed);
    dst.with_file_name(format!("~{name}.{}-{n}.folio-partial", std::process::id()))
}

/// Copies a file to a staging file beside `dst`, then publishes it with one rename.
fn copy_then_commit(
    kind: Kind,
    src: &Path,
    dst: &Path,
    md: &std::fs::Metadata,
    overwrite: bool,
    top: bool,
    ctx: &mut Ctx,
    tally: &mut Tally,
) -> Result<bool, Stop> {
    let before = (md.len(), md.modified().ok());
    let staging = staging_path(dst);
    let mut reported = 0u64;
    let status = ctx.status.clone();
    let cancel = ctx.cancel.clone();
    let copied = win::copy_file(src, &staging, &cancel, &mut |n| {
        if n > reported {
            status.lock().unwrap().done_bytes += n - reported;
            reported = n;
        }
    });
    let fail = |ctx: &Ctx, tally: &mut Tally, msg: String| -> Result<bool, Stop> {
        if top {
            return Err(Stop::Failed(msg));
        }
        tally.issues += 1;
        ctx.detail(src, Some(dst), Outcome::Failed(msg));
        Ok(false)
    };
    if let Err(e) = copied {
        remove_staging(&staging);
        {
            let mut st = status.lock().unwrap();
            st.done_bytes = st.done_bytes.saturating_sub(reported);
        }
        return if is_cancel(&e) { Err(Stop::Cancelled) } else { fail(ctx, tally, io_msg(&e)) };
    }
    if overwrite {
        clear_readonly(dst);
    }
    // Exclusive unless the user chose Replace: a file that appeared meanwhile is kept.
    if let Err(e) = win::move_file(&staging, dst, overwrite) {
        remove_staging(&staging);
        return fail(ctx, tally, io_msg(&e));
    }
    tally.done += 1;
    if kind == Kind::Move {
        let now = src.symlink_metadata().ok().map(|m| (m.len(), m.modified().ok()));
        if now == Some(before) {
            clear_readonly(src);
            if let Err(e) = std::fs::remove_file(src) {
                tally.issues += 1;
                ctx.detail(src, Some(dst), Outcome::Partial(format!("Copied, but the original couldn't be removed: {}", io_msg(&e))));
            }
        } else {
            tally.issues += 1;
            ctx.detail(
                src,
                Some(dst),
                Outcome::Partial("The original changed during the move, so it was kept; the copy has the earlier contents.".into()),
            );
        }
    }
    Ok(true)
}

fn remove_staging(p: &Path) {
    clear_readonly(p);
    let _ = std::fs::remove_file(p);
}

fn clear_readonly(p: &Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        let mut perms = md.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(p, perms);
        }
    }
}

#[derive(Debug)]
enum DeleteStop {
    Cancelled,
    Failed(String),
}

/// Permanently deletes a file or folder tree (never following links), clearing read-only
/// flags as needed. Checks `cancel` between entries and counts what was deleted.
fn delete_tree(p: &Path, cancel: &AtomicBool, deleted: &mut usize) -> Result<(), DeleteStop> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DeleteStop::Cancelled);
    }
    let md = p.symlink_metadata().map_err(|e| DeleteStop::Failed(io_msg(&e)))?;
    if md.is_dir() && !is_link(&md) {
        let rd = std::fs::read_dir(p).map_err(|e| DeleteStop::Failed(io_msg(&e)))?;
        let mut first_err = None;
        for entry in rd.flatten() {
            match delete_tree(&entry.path(), cancel, deleted) {
                Ok(()) => {}
                Err(DeleteStop::Cancelled) => return Err(DeleteStop::Cancelled),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        clear_readonly(p);
        std::fs::remove_dir(p).map_err(|e| DeleteStop::Failed(io_msg(&e)))?;
    } else if md.is_dir() || p.is_dir() {
        // Junction / directory symlink: remove the link, never its target.
        std::fs::remove_dir(p).map_err(|e| DeleteStop::Failed(io_msg(&e)))?;
    } else {
        clear_readonly(p);
        std::fs::remove_file(p).map_err(|e| DeleteStop::Failed(io_msg(&e)))?;
    }
    *deleted += 1;
    Ok(())
}

// ---- undo -------------------------------------------------------------------------------

/// Fingerprint of a file or folder tree (doesn't follow links).
pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let md = path.symlink_metadata().ok()?;
    let mut fp = Fingerprint { newest: md.modified().ok(), ..Default::default() };
    if !md.is_dir() || is_link(&md) {
        fp.files = 1;
        fp.bytes = md.len();
        return Some(fp);
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).ok()?;
        for entry in rd.flatten() {
            let Ok(md) = entry.path().symlink_metadata() else { return None };
            fp.newest = fp.newest.max(md.modified().ok());
            if md.is_dir() && !is_link(&md) {
                fp.dirs += 1;
                stack.push(entry.path());
            } else {
                fp.files += 1;
                fp.bytes += md.len();
            }
        }
    }
    Some(fp)
}

/// Identity of an item right now. `content`: include a fingerprint (needed before deleting
/// it on undo); otherwise one is only taken when the file system has no stable file IDs.
pub fn stamp(path: &Path, content: bool) -> Stamp {
    let id = win::file_id(path);
    let fp = if content || id.is_none() { fingerprint(path) } else { None };
    Stamp { id, fp }
}

/// Checks that `path` is still the item described by `expected`.
fn verify(path: &Path, expected: &Stamp) -> Result<(), String> {
    if path.symlink_metadata().is_err() {
        return Err("It's no longer there (it was moved, renamed or deleted since).".into());
    }
    let now = stamp(path, expected.fp.is_some());
    if expected.id.is_some() && now.id != expected.id {
        return Err("A different item has this name now, so it was left alone.".into());
    }
    if expected.fp.is_some() && now.fp != expected.fp {
        return Err("It was changed after the operation, so it was left alone.".into());
    }
    Ok(())
}

/// Reverses recorded effects, newest first. Never overwrites anything: an item whose
/// original location is taken again is skipped. `remove` deletes copies (the Recycle Bin
/// in the app).
fn run_undo(effects: &[Effect], ctx: &mut Ctx, remove: &dyn Fn(&Path) -> Result<(), String>) {
    for effect in effects.iter().rev() {
        if ctx.cancelled() {
            match effect {
                Effect::MergedDir { .. } => {}
                Effect::Moved { to: p, .. } | Effect::Created { path: p, .. } | Effect::Overwrote { path: p } | Effect::Unsupported { path: p, .. } => {
                    ctx.push(p, None, Outcome::Cancelled)
                }
            }
            continue;
        }
        match effect {
            Effect::Created { path, stamp } => {
                ctx.set_current(path);
                let outcome = match verify(path, stamp) {
                    Err(e) => Outcome::Skipped(e),
                    Ok(()) => match remove(path) {
                        Ok(()) => Outcome::Done,
                        Err(e) if e == "Cancelled." => Outcome::Cancelled,
                        Err(e) => Outcome::Failed(e),
                    },
                };
                ctx.push(path, None, outcome);
            }
            Effect::Overwrote { path } => ctx.push(
                path,
                None,
                Outcome::Skipped(
                    "This copy replaced an existing file. The earlier version can't be brought back because no backup was kept, so the file was left as it is."
                        .into(),
                ),
            ),
            Effect::Unsupported { path, reason } => ctx.push(path, None, Outcome::Skipped(reason.clone())),
            Effect::Moved { from, to, stamp, replaced } => {
                ctx.set_current(to);
                if let Err(e) = verify(to, stamp) {
                    ctx.push(to, Some(from.clone()), Outcome::Skipped(e));
                    continue;
                }
                if from.symlink_metadata().is_ok() {
                    ctx.push(
                        to,
                        Some(from.clone()),
                        Outcome::Skipped("Something with this name is at the original location again; nothing was overwritten.".into()),
                    );
                    continue;
                }
                if let Some(parent) = from.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        ctx.push(to, Some(from.clone()), Outcome::Failed(format!("The original folder couldn't be recreated: {}", io_msg(&e))));
                        continue;
                    }
                }
                let mut tally = Tally::default();
                let outcome = match node(Kind::Move, to, from, false, true, false, ctx, &mut tally) {
                    Ok(()) if tally.issues == 0 => Outcome::Done,
                    Ok(()) => Outcome::Partial("Some items inside couldn't be moved back — see Details.".into()),
                    Err(Stop::Cancelled) => Outcome::Cancelled,
                    Err(Stop::Failed(e)) if tally.done > 0 => Outcome::Partial(e),
                    Err(Stop::Failed(e)) => Outcome::Failed(e),
                };
                if *replaced && outcome == Outcome::Done {
                    ctx.detail(
                        from,
                        Some(to),
                        Outcome::Partial("Moved back. The file it had replaced can't be restored (no backup was kept).".into()),
                    );
                }
                ctx.push(to, Some(from.clone()), outcome);
            }
            Effect::MergedDir { from, to } => {
                // Children were moved back already (newest first); recreate an emptied source.
                if from.symlink_metadata().is_err() && to.is_dir() {
                    if let Err(e) = std::fs::create_dir_all(from) {
                        ctx.detail(from, Some(to), Outcome::Failed(format!("The original folder couldn't be recreated: {}", io_msg(&e))));
                    }
                }
            }
        }
    }
}

/// Creates a folder after validating the name.
pub fn create_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    fs::validate_name(name)?;
    let p = dir.join(name);
    if p.symlink_metadata().is_ok() {
        return Err(format!("\"{name}\" already exists here."));
    }
    std::fs::create_dir(&p).map_err(|e| io_msg(&e))?;
    Ok(p)
}

/// Creates an empty file after validating the name; never replaces an existing item.
pub fn create_file(dir: &Path, name: &str) -> Result<PathBuf, String> {
    fs::validate_name(name)?;
    let p = dir.join(name);
    std::fs::OpenOptions::new().write(true).create_new(true).open(&p).map_err(|e| io_msg(&e))?;
    Ok(p)
}

/// Renames an item in place after validating the new name. Never replaces another item.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    fs::validate_name(new_name)?;
    let parent = path.parent().ok_or("This item can't be renamed.")?;
    let target = parent.join(new_name);
    let only_case_change = path.file_name().is_some_and(|old| old.to_string_lossy().eq_ignore_ascii_case(new_name));
    if !only_case_change && target.symlink_metadata().is_ok() {
        return Err(format!("\"{new_name}\" already exists in this folder."));
    }
    std::fs::rename(path, &target).map_err(|e| io_msg(&e))?;
    Ok(target)
}

/// Modification time, for checks that a file didn't change.
#[allow(dead_code)]
pub fn mtime(p: &Path) -> Option<SystemTime> {
    p.symlink_metadata().ok().and_then(|m| m.modified().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    fn run_sync(kind: Kind, sources: &[PathBuf], dest: Option<&Path>, answer: Resolution) -> Status {
        let status = Arc::new(Mutex::new(Status { total_items: sources.len(), ..Default::default() }));
        let mut ctx = Ctx { status: status.clone(), cancel: Arc::new(AtomicBool::new(false)), policy: None, ask: Asker::Fixed(answer) };
        run(kind, sources, dest, &mut ctx);
        let s = status.lock().unwrap().clone();
        s
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn holder(name: &str) -> win::LockHolder {
        win::LockHolder { pid: 1, started: 0, name: name.into(), closable: true }
    }

    #[test]
    fn holder_names_replace_the_generic_in_use_message() {
        let h = [holder("Word"), holder("Excel")];
        assert_eq!(with_holders(Outcome::Failed(IN_USE.into()), &h), Outcome::Failed("It's open in Word, Excel.".into()));
        assert_eq!(
            with_holders(Outcome::Partial(format!("Copied, but the original couldn't be removed: {IN_USE}")), &h[..1]),
            Outcome::Partial("Copied, but the original couldn't be removed: It's open in Word.".into())
        );
        assert_eq!(with_holders(Outcome::Failed(ACCESS_DENIED.into()), &h[..1]), Outcome::Failed("Access denied. It's open in Word.".into()));
        assert_eq!(with_holders(Outcome::Failed(IN_USE.into()), &[]), Outcome::Failed(IN_USE.into()), "unknown holder: message unchanged");
    }

    #[test]
    fn files_under_lists_nested_files_up_to_the_cap() {
        let t = TempDir::new("ops-files-under");
        write(&t.0.join("a.txt"), "a");
        write(&t.0.join("sub").join("b.txt"), "b");
        write(&t.0.join("sub").join("deeper").join("c.txt"), "c");
        let mut all = files_under(&t.0, 100);
        all.sort();
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(files_under(&t.0, 2).len(), 2);
        assert_eq!(files_under(&t.0.join("a.txt"), 100), vec![t.0.join("a.txt")]);
        assert!(files_under(&t.0.join("missing"), 100).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_file_names_the_app_holding_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = TempDir::new("ops-locked");
        let dir = t.0.join("folder");
        write(&dir.join("locked.txt"), "x");
        // Opened without sharing: deleting it fails with a sharing violation.
        let file = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("locked.txt")).unwrap();
        let s = run_sync(Kind::DeletePermanently, &[dir.clone()], None, Resolution::Skip);
        drop(file);
        let r = &s.results[0];
        assert!(matches!(&r.outcome, Outcome::Failed(m) if m.contains("open in Folio")), "{:?}", r.outcome);
        assert_eq!(r.holders.len(), 1);
        assert_eq!(r.holders[0].pid, std::process::id());
        assert!(!r.holders[0].closable, "Folio never offers to close itself");
    }

    fn no_staging_files(dir: &Path) -> bool {
        walk(dir).iter().all(|p| !p.to_string_lossy().ends_with(".folio-partial"))
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                out.push(e.path());
                if e.path().is_dir() {
                    out.extend(walk(&e.path()));
                }
            }
        }
        out
    }

    #[test]
    fn copy_and_conflicts() {
        let t = TempDir::new("ops-copy");
        let (src, dst) = (t.0.join("src"), t.0.join("dst"));
        write(&src.join("a.txt"), "new");
        write(&src.join("dir").join("inner.txt"), "inner");
        write(&dst.join("a.txt"), "old");
        let items = vec![src.join("a.txt"), src.join("dir")];

        let s = run_sync(Kind::Copy, &items, Some(&dst), Resolution::Skip);
        assert!(matches!(s.results[0].outcome, Outcome::Skipped(_)));
        assert_eq!(s.results[1].outcome, Outcome::Done);
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(dst.join("dir").join("inner.txt")).unwrap(), "inner");

        let s = run_sync(Kind::Copy, &items[..1], Some(&dst), Resolution::KeepBoth);
        assert_eq!(s.results[0].target.as_deref(), Some(dst.join("a (2).txt").as_path()));
        assert_eq!(std::fs::read_to_string(dst.join("a (2).txt")).unwrap(), "new");

        let s = run_sync(Kind::Copy, &items[..1], Some(&dst), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "new");
        assert!(src.join("a.txt").exists(), "copy keeps the source");
        assert!(no_staging_files(&t.0));
    }

    #[test]
    fn copy_into_same_folder_makes_a_copy() {
        let t = TempDir::new("ops-dup");
        write(&t.0.join("r.txt"), "x");
        let s = run_sync(Kind::Copy, &[t.0.join("r.txt")], Some(&t.0), Resolution::Skip);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(t.0.join("r - Copy.txt").exists());
    }

    #[test]
    fn move_rules() {
        let t = TempDir::new("ops-move");
        let a = t.0.join("a");
        write(&a.join("sub").join("f.txt"), "f");
        write(&t.0.join("loose.txt"), "l");
        let s = run_sync(Kind::Move, &[a.clone()], Some(&a.join("sub")), Resolution::Skip);
        assert!(matches!(&s.results[0].outcome, Outcome::Failed(m) if m.contains("inside the source")));
        assert!(a.join("sub").join("f.txt").exists());
        let s = run_sync(Kind::Move, &[t.0.join("loose.txt")], Some(&t.0), Resolution::Skip);
        assert!(matches!(s.results[0].outcome, Outcome::Skipped(_)));
        let s = run_sync(Kind::Move, &[t.0.join("loose.txt"), t.0.join("ghost.txt")], Some(&a), Resolution::Skip);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(matches!(s.results[1].outcome, Outcome::Failed(_)));
        assert!(a.join("loose.txt").exists() && !t.0.join("loose.txt").exists());
        write(&t.0.join("loose.txt"), "newer");
        let s = run_sync(Kind::Move, &[t.0.join("loose.txt")], Some(&a), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert_eq!(std::fs::read_to_string(a.join("loose.txt")).unwrap(), "newer");
        write(&t.0.join("sub"), "file named like a folder");
        let s = run_sync(Kind::Move, &[t.0.join("sub")], Some(&a), Resolution::Replace);
        assert!(matches!(&s.results[0].outcome, Outcome::Failed(m) if m.contains("folder with a file")));
        assert_eq!(s.total_bytes, 0, "same-volume moves don't pre-scan sizes");
    }

    /// Codex P0: a failed Move → Replace must not delete the existing destination.
    #[cfg(windows)]
    #[test]
    fn failed_replace_move_keeps_destination() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = TempDir::new("ops-lockedmove");
        write(&t.0.join("s").join("x.txt"), "source");
        write(&t.0.join("d").join("x.txt"), "destination");
        // Open the source without FILE_SHARE_DELETE so it can't be renamed.
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(t.0.join("s").join("x.txt")).unwrap();
        let s = run_sync(Kind::Move, &[t.0.join("s").join("x.txt")], Some(&t.0.join("d")), Resolution::Replace);
        assert!(matches!(s.results[0].outcome, Outcome::Failed(_)), "{:?}", s.results[0].outcome);
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("x.txt")).unwrap(), "destination");
        assert!(t.0.join("s").join("x.txt").exists());
    }

    /// Codex P0: cancelling a Copy → Replace must leave the old file untouched.
    #[test]
    fn cancelled_replace_copy_keeps_destination() {
        let t = TempDir::new("ops-cancelreplace");
        write(&t.0.join("s").join("big.bin"), &"x".repeat(256 * 1024 * 1024));
        write(&t.0.join("d").join("big.bin"), "old contents");
        let status = Arc::new(Mutex::new(Status::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut ctx = Ctx { status: status.clone(), cancel: cancel.clone(), policy: Some(Resolution::Replace), ask: Asker::Fixed(Resolution::Replace) };
        // Cancel as soon as copying starts.
        let c2 = cancel.clone();
        let st2 = status.clone();
        let watcher = std::thread::spawn(move || {
            for _ in 0..2000 {
                if st2.lock().unwrap().done_bytes > 0 {
                    c2.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            c2.store(true, Ordering::Relaxed);
        });
        run(Kind::Copy, &[t.0.join("s").join("big.bin")], Some(&t.0.join("d")), &mut ctx);
        watcher.join().unwrap();
        let out = status.lock().unwrap().results[0].outcome.clone();
        assert_eq!(out, Outcome::Cancelled, "the copy should have been cancelled mid-way");
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("big.bin")).unwrap(), "old contents");
        assert!(no_staging_files(&t.0));
    }

    /// Codex P0: merging folders asks per child and never writes through a junction.
    #[cfg(windows)]
    #[test]
    fn merge_prompts_children_and_skips_junction_targets() {
        let t = TempDir::new("ops-junction");
        let outside = t.0.join("outside");
        write(&outside.join("victim.txt"), "must survive");
        write(&t.0.join("s").join("d").join("victim.txt"), "attacker");
        write(&t.0.join("s").join("d").join("plain.txt"), "new plain");
        write(&t.0.join("t").join("d").join("plain.txt"), "old plain");
        std::fs::create_dir_all(t.0.join("t").join("d")).unwrap();
        // t\d\inner -> outside (junction); and a source folder with the same name.
        write(&t.0.join("s").join("d").join("inner").join("victim.txt"), "attacker");
        let junction = t.0.join("t").join("d").join("inner");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "mklink /J failed");
        // Skip for prompts: the plain.txt conflict must be asked (and skipped).
        let s = run_sync(Kind::Copy, &[t.0.join("s").join("d")], Some(&t.0.join("t")), Resolution::Skip);
        assert_eq!(s.results[0].outcome, Outcome::Skipped("An item with this name already exists.".into()));
        // Replace everything: the junction must still not be written through.
        let s = run_sync(Kind::Copy, &[t.0.join("s").join("d")], Some(&t.0.join("t")), Resolution::Replace);
        assert!(matches!(s.results[0].outcome, Outcome::Partial(_)), "{:?}", s.results[0].outcome);
        assert_eq!(std::fs::read_to_string(outside.join("victim.txt")).unwrap(), "must survive");
        assert_eq!(std::fs::read_to_string(t.0.join("t").join("d").join("plain.txt")).unwrap(), "new plain");
        assert!(s.details.iter().any(|d| d.source.ends_with("inner")));
        let _ = std::fs::remove_dir(&junction);
    }

    /// Codex P0: a copy+delete move only deletes what it copied.
    #[test]
    fn cross_volume_style_move_keeps_files_added_meanwhile() {
        let t = TempDir::new("ops-movekeep");
        write(&t.0.join("s").join("d").join("a.txt"), "a");
        write(&t.0.join("t").join("d").join("z.txt"), "existing");
        // Replace (merge) forces the per-file path; add a file after the snapshot by
        // making the destination conflict trigger first.
        let status = Arc::new(Mutex::new(Status::default()));
        let mut ctx = Ctx { status: status.clone(), cancel: Arc::new(AtomicBool::new(false)), policy: None, ask: Asker::Fixed(Resolution::Replace) };
        let mut tally = Tally::default();
        // Simulate "created during the move": snapshot happens inside node(); create a file
        // in the source right after by moving only a.txt via node on the child.
        node(Kind::Move, &t.0.join("s").join("d").join("a.txt"), &t.0.join("t").join("d").join("a.txt"), false, false, true, &mut ctx, &mut tally).unwrap();
        write(&t.0.join("s").join("d").join("late.txt"), "late");
        // Now the folder isn't empty: removing it must fail softly and keep late.txt.
        node(Kind::Move, &t.0.join("s").join("d"), &t.0.join("t").join("d"), true, false, true, &mut ctx, &mut tally).unwrap();
        assert!(t.0.join("t").join("d").join("late.txt").exists() || t.0.join("s").join("d").join("late.txt").exists());
        assert!(t.0.join("t").join("d").join("a.txt").exists());
        assert!(no_staging_files(&t.0));
    }

    #[test]
    fn move_that_copies_keeps_changed_source() {
        let t = TempDir::new("ops-changed");
        write(&t.0.join("s").join("f.txt"), "v1");
        let src = t.0.join("s").join("f.txt");
        let md = src.symlink_metadata().unwrap();
        // Change the source after "reading" its metadata, then commit as a move.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&src, "v2 longer");
        let status = Arc::new(Mutex::new(Status::default()));
        let mut ctx = Ctx { status, cancel: Arc::new(AtomicBool::new(false)), policy: None, ask: Asker::Fixed(Resolution::Skip) };
        let mut tally = Tally::default();
        std::fs::create_dir_all(t.0.join("d")).unwrap();
        copy_then_commit(Kind::Move, &src, &t.0.join("d").join("f.txt"), &md, false, false, &mut ctx, &mut tally).unwrap();
        assert!(src.exists(), "changed source must be kept");
        assert_eq!(tally.issues, 1);
    }

    /// Codex P0 #2 (race): a target created after the conflict check is never overwritten
    /// by a non-Replace commit; the staging file is cleaned up and the outcome is reported.
    #[test]
    fn concurrent_target_is_not_overwritten() {
        let t = TempDir::new("ops-race");
        write(&t.0.join("s").join("f.txt"), "incoming");
        // Simulates another app creating the file between our check and our commit.
        write(&t.0.join("d").join("f.txt"), "created meanwhile");
        let src = t.0.join("s").join("f.txt");
        let md = src.symlink_metadata().unwrap();
        let status = Arc::new(Mutex::new(Status::default()));
        let mut ctx = Ctx { status: status.clone(), cancel: Arc::new(AtomicBool::new(false)), policy: None, ask: Asker::Fixed(Resolution::Skip) };
        let mut tally = Tally::default();
        copy_then_commit(Kind::Copy, &src, &t.0.join("d").join("f.txt"), &md, false, false, &mut ctx, &mut tally).unwrap();
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("f.txt")).unwrap(), "created meanwhile");
        assert_eq!(tally.issues, 1);
        assert!(matches!(status.lock().unwrap().details[0].outcome, Outcome::Failed(_)));
        assert!(no_staging_files(&t.0));
        // Same for a same-volume move without Replace.
        let mut tally = Tally::default();
        node(Kind::Move, &src, &t.0.join("d").join("f.txt"), false, false, true, &mut ctx, &mut tally).unwrap();
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("f.txt")).unwrap(), "created meanwhile");
        assert!(src.exists());
    }

    #[test]
    fn replace_folder_merges() {
        let t = TempDir::new("ops-merge");
        write(&t.0.join("s").join("d").join("one.txt"), "1");
        write(&t.0.join("t").join("d").join("two.txt"), "2");
        let s = run_sync(Kind::Copy, &[t.0.join("s").join("d")], Some(&t.0.join("t")), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(t.0.join("t").join("d").join("one.txt").exists());
        assert!(t.0.join("t").join("d").join("two.txt").exists());
        // Move-merge on the same volume removes the emptied source folder.
        write(&t.0.join("s2").join("d").join("three.txt"), "3");
        let s = run_sync(Kind::Move, &[t.0.join("s2").join("d")], Some(&t.0.join("t")), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(!t.0.join("s2").join("d").exists());
        assert!(t.0.join("t").join("d").join("three.txt").exists());
    }

    #[test]
    fn cancellation_marks_remaining_items() {
        let t = TempDir::new("ops-cancel");
        write(&t.0.join("a.txt"), "a");
        write(&t.0.join("b.txt"), "b");
        std::fs::create_dir(t.0.join("out")).unwrap();
        let status = Arc::new(Mutex::new(Status::default()));
        let mut ctx = Ctx { status: status.clone(), cancel: Arc::new(AtomicBool::new(true)), policy: None, ask: Asker::Fixed(Resolution::Skip) };
        run(Kind::Copy, &[t.0.join("a.txt"), t.0.join("b.txt")], Some(&t.0.join("out")), &mut ctx);
        let s = status.lock().unwrap();
        assert!(s.results.iter().all(|r| r.outcome == Outcome::Cancelled));
        assert!(!t.0.join("out").join("a.txt").exists());
    }

    #[test]
    fn threaded_conflict_round_trip() {
        let t = TempDir::new("ops-thread");
        write(&t.0.join("s").join("x.txt"), "new");
        write(&t.0.join("d").join("x.txt"), "old");
        let op = start(Kind::Copy, vec![t.0.join("s").join("x.txt")], Some(t.0.join("d")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while op.snapshot().conflict.is_none() {
            assert!(std::time::Instant::now() < deadline, "no conflict raised");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        op.answer(Resolution::Replace, true);
        while !op.snapshot().finished {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("x.txt")).unwrap(), "new");
        assert_eq!(op.snapshot().results[0].outcome, Outcome::Done);
    }

    #[test]
    fn permanent_delete_and_recycle_refusal() {
        let t = TempDir::new("ops-delete");
        let ro = t.0.join("tree").join("readonly.txt");
        write(&ro, "x");
        let mut perms = std::fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro, perms).unwrap();
        let s = run_sync(Kind::DeletePermanently, &[t.0.join("tree"), t.0.join("missing")], None, Resolution::Skip);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(matches!(s.results[1].outcome, Outcome::Failed(_)));
        assert!(!t.0.join("tree").exists());
        let s = run_sync(Kind::Recycle, &[PathBuf::from(r"\\127.0.0.1\nonexistent-share\x.txt")], None, Resolution::Skip);
        assert!(matches!(s.results[0].outcome, Outcome::Failed(_)));
    }

    #[test]
    fn permanent_delete_cancels_inside_folders() {
        let t = TempDir::new("ops-delcancel");
        for i in 0..50 {
            write(&t.0.join("tree").join(format!("f{i}.txt")), "x");
        }
        let cancel = AtomicBool::new(true);
        let mut n = 0;
        assert!(matches!(delete_tree(&t.0.join("tree"), &cancel, &mut n), Err(DeleteStop::Cancelled)));
        assert_eq!(n, 0);
        assert_eq!(std::fs::read_dir(t.0.join("tree")).unwrap().count(), 50);
    }

    #[test]
    fn create_and_rename_validate() {
        let t = TempDir::new("ops-names");
        assert!(create_folder(&t.0, "bad:name").is_err());
        let d = create_folder(&t.0, "Good").unwrap();
        assert!(create_folder(&t.0, "Good").is_err());
        assert!(rename(&d, "CON").is_err());
        write(&t.0.join("other"), "");
        assert!(rename(&d, "other").is_err());
        let d = rename(&d, "good").unwrap();
        assert!(d.ends_with("good"));
        assert!(rename(&d, "Renamed").unwrap().exists());
    }

    // ---- undo regressions (Codex audit P0) ----

    fn undo_sync(effects: &[Effect]) -> Status {
        let status = Arc::new(Mutex::new(Status::default()));
        let mut ctx = Ctx { status: status.clone(), cancel: Arc::new(AtomicBool::new(false)), policy: None, ask: Asker::Fixed(Resolution::Skip) };
        // Tests delete permanently instead of filling the real Recycle Bin.
        let remove = |p: &Path| -> Result<(), String> {
            let mut n = 0;
            delete_tree(p, &AtomicBool::new(false), &mut n).map_err(|e| format!("{e:?}"))
        };
        run_undo(effects, &mut ctx, &remove);
        let s = status.lock().unwrap().clone();
        s
    }

    #[test]
    fn undo_copy_merged_into_existing_folder_keeps_preexisting_items() {
        let t = TempDir::new("undo-merge-copy");
        write(&t.0.join("s").join("d").join("new.txt"), "new");
        write(&t.0.join("s").join("d").join("sub").join("deep.txt"), "deep");
        write(&t.0.join("t").join("d").join("mine.txt"), "pre-existing sibling");
        write(&t.0.join("t").join("d").join("sub").join("old.txt"), "pre-existing nested");
        let s = run_sync(Kind::Copy, &[t.0.join("s").join("d")], Some(&t.0.join("t")), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        // The existing folders are merges, never "created".
        assert!(!s.effects.iter().any(|e| matches!(e, Effect::Created { path, .. } if path == &t.0.join("t").join("d") || path == &t.0.join("t").join("d").join("sub"))));
        let u = undo_sync(&s.effects);
        assert!(u.results.iter().all(|r| r.outcome == Outcome::Done), "{:?}", u.results);
        assert!(t.0.join("t").join("d").join("mine.txt").exists(), "pre-existing sibling must survive undo");
        assert!(t.0.join("t").join("d").join("sub").join("old.txt").exists(), "pre-existing nested item must survive undo");
        assert!(!t.0.join("t").join("d").join("new.txt").exists());
        assert!(!t.0.join("t").join("d").join("sub").join("deep.txt").exists());
        assert!(t.0.join("s").join("d").join("new.txt").exists(), "copy undo never touches the source");
    }

    #[test]
    fn undo_copy_replace_is_reported_not_faked() {
        let t = TempDir::new("undo-replace-copy");
        write(&t.0.join("s").join("a.txt"), "new");
        write(&t.0.join("d").join("a.txt"), "old");
        let s = run_sync(Kind::Copy, &[t.0.join("s").join("a.txt")], Some(&t.0.join("d")), Resolution::Replace);
        assert_eq!(s.effects, vec![Effect::Overwrote { path: t.0.join("d").join("a.txt") }]);
        let u = undo_sync(&s.effects);
        assert!(matches!(&u.results[0].outcome, Outcome::Skipped(m) if m.contains("no backup")));
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("a.txt")).unwrap(), "new", "the replacement is left in place");
    }

    #[test]
    fn undo_move_with_keep_both_restores_the_exact_original_name() {
        let t = TempDir::new("undo-keepboth-move");
        write(&t.0.join("s").join("a.txt"), "moved");
        write(&t.0.join("d").join("a.txt"), "already there");
        let s = run_sync(Kind::Move, &[t.0.join("s").join("a.txt")], Some(&t.0.join("d")), Resolution::KeepBoth);
        assert_eq!(s.results[0].target.as_deref(), Some(t.0.join("d").join("a (2).txt").as_path()));
        let u = undo_sync(&s.effects);
        assert_eq!(u.results[0].outcome, Outcome::Done, "{:?}", u.results);
        assert_eq!(std::fs::read_to_string(t.0.join("s").join("a.txt")).unwrap(), "moved");
        assert!(!t.0.join("d").join("a (2).txt").exists());
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("a.txt")).unwrap(), "already there");
    }

    #[test]
    fn undo_move_merge_moves_back_only_moved_children() {
        let t = TempDir::new("undo-merge-move");
        write(&t.0.join("s").join("d").join("one.txt"), "1");
        std::fs::create_dir_all(t.0.join("s").join("d").join("empty")).unwrap();
        write(&t.0.join("t").join("d").join("two.txt"), "pre-existing");
        std::fs::create_dir_all(t.0.join("t").join("d").join("empty")).unwrap();
        let s = run_sync(Kind::Move, &[t.0.join("s").join("d")], Some(&t.0.join("t")), Resolution::Replace);
        assert_eq!(s.results[0].outcome, Outcome::Done);
        assert!(!t.0.join("s").join("d").exists());
        let u = undo_sync(&s.effects);
        assert!(u.results.iter().all(|r| r.outcome == Outcome::Done), "{:?}", u.results);
        assert_eq!(std::fs::read_to_string(t.0.join("s").join("d").join("one.txt")).unwrap(), "1");
        assert!(t.0.join("s").join("d").join("empty").is_dir(), "merged empty folder is recreated");
        assert!(t.0.join("t").join("d").join("two.txt").exists(), "existing destination folder is not moved back wholesale");
        assert!(t.0.join("t").join("d").join("empty").is_dir());
        assert!(!t.0.join("t").join("d").join("one.txt").exists());
    }

    #[test]
    fn undo_skips_changed_or_replaced_targets() {
        let t = TempDir::new("undo-changed");
        write(&t.0.join("s").join("c.txt"), "copy me");
        write(&t.0.join("s").join("m.txt"), "move me");
        std::fs::create_dir_all(t.0.join("d")).unwrap();
        let c = run_sync(Kind::Copy, &[t.0.join("s").join("c.txt")], Some(&t.0.join("d")), Resolution::Skip);
        let m = run_sync(Kind::Move, &[t.0.join("s").join("m.txt")], Some(&t.0.join("d")), Resolution::Skip);
        // Edit the copy; swap the moved file for a different one with the same name.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&t.0.join("d").join("c.txt"), "edited after the copy");
        std::fs::remove_file(t.0.join("d").join("m.txt")).unwrap();
        write(&t.0.join("d").join("m.txt"), "a different file");
        let u = undo_sync(&c.effects);
        assert!(matches!(u.results[0].outcome, Outcome::Skipped(_)), "{:?}", u.results);
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("c.txt")).unwrap(), "edited after the copy");
        let u = undo_sync(&m.effects);
        assert!(matches!(u.results[0].outcome, Outcome::Skipped(_)), "{:?}", u.results);
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("m.txt")).unwrap(), "a different file");
        assert!(!t.0.join("s").join("m.txt").exists());
    }

    #[test]
    fn undo_move_never_overwrites_a_reappeared_original() {
        let t = TempDir::new("undo-reappeared");
        write(&t.0.join("s").join("x.txt"), "moved");
        std::fs::create_dir_all(t.0.join("d")).unwrap();
        let s = run_sync(Kind::Move, &[t.0.join("s").join("x.txt")], Some(&t.0.join("d")), Resolution::Skip);
        write(&t.0.join("s").join("x.txt"), "new file at the old place");
        let u = undo_sync(&s.effects);
        assert!(matches!(u.results[0].outcome, Outcome::Skipped(_)));
        assert_eq!(std::fs::read_to_string(t.0.join("s").join("x.txt")).unwrap(), "new file at the old place");
        assert_eq!(std::fs::read_to_string(t.0.join("d").join("x.txt")).unwrap(), "moved");
    }

    #[test]
    fn undo_plain_copy_and_move_round_trip() {
        let t = TempDir::new("undo-plain");
        write(&t.0.join("s").join("dir").join("f.txt"), "f");
        write(&t.0.join("s").join("g.txt"), "g");
        std::fs::create_dir_all(t.0.join("d")).unwrap();
        let items = vec![t.0.join("s").join("dir"), t.0.join("s").join("g.txt")];
        let c = run_sync(Kind::Copy, &items, Some(&t.0.join("d")), Resolution::Skip);
        assert_eq!(c.effects.len(), 2);
        let u = undo_sync(&c.effects);
        assert!(u.results.iter().all(|r| r.outcome == Outcome::Done));
        assert!(!t.0.join("d").join("dir").exists() && !t.0.join("d").join("g.txt").exists());
        let m = run_sync(Kind::Move, &items, Some(&t.0.join("d")), Resolution::Skip);
        let u = undo_sync(&m.effects);
        assert!(u.results.iter().all(|r| r.outcome == Outcome::Done), "{:?}", u.results);
        assert!(t.0.join("s").join("dir").join("f.txt").exists() && t.0.join("s").join("g.txt").exists());
        assert_eq!(std::fs::read_dir(t.0.join("d")).unwrap().count(), 0);
    }

    #[test]
    fn undo_replace_move_moves_back_and_says_the_old_file_is_gone() {
        let t = TempDir::new("undo-replace-move");
        write(&t.0.join("s").join("a.txt"), "incoming");
        write(&t.0.join("d").join("a.txt"), "overwritten");
        let s = run_sync(Kind::Move, &[t.0.join("s").join("a.txt")], Some(&t.0.join("d")), Resolution::Replace);
        assert!(matches!(s.effects[0], Effect::Moved { replaced: true, .. }));
        let u = undo_sync(&s.effects);
        assert_eq!(u.results[0].outcome, Outcome::Done);
        assert!(u.details.iter().any(|d| matches!(&d.outcome, Outcome::Partial(m) if m.contains("can't be restored"))));
        assert_eq!(std::fs::read_to_string(t.0.join("s").join("a.txt")).unwrap(), "incoming");
        assert!(!t.0.join("d").join("a.txt").exists());
    }
}
