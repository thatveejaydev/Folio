//! Explorer window state and behaviour: tabs, history, selection, async listing, live
//! updates, file operations, menus and dialogs. Rendering lives in `view.rs`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;
use notify::Watcher;

use crate::fs::{self, DirStats, DriveInfo, Entry, Location, SortKey};
use crate::ops::{self, Kind, Operation, Outcome, Resolution};
use crate::prefs::{NewTabTarget, Prefs, Startup, ThemePref, ViewMode};
use crate::win;
use crate::{icons, media, shell};

actions!(
    ferrule,
    [
        NewTab, CloseTab, NextTab, PrevTab, Back, Forward, Up, Refresh, EditPath, ToggleHidden, ToggleProtected,
        NewWindow, NewFolder, Paste, FocusFilter, FocusList, OpenSelected, SelectNext, SelectPrev, ExtendNext,
        ExtendPrev, SelectFirst, SelectLast, ExtendFirst, ExtendLast, PageDown, PageUp, ExtendPageDown,
        ExtendPageUp, SelectAll, ClearSelection, Rename, Delete, DeletePermanently, Copy, Cut, CopyPath,
        Properties, ContextMenu, CompletionNext, CompletionPrev, AcceptCompletion, CancelEdit, ClearFilter,
        CancelRename, MenuNext, MenuPrev, MenuConfirm, MenuClose, DialogCancel, Undo, ReopenClosedTab, ShowHistory,
        SelectLeft, SelectRight, ExtendLeft, ExtendRight, CursorNext, CursorPrev, CursorLeft, CursorRight, CursorFirst,
        CursorLast, CursorPageDown, CursorPageUp, ToggleCursorSelection, ViewLarger, ViewSmaller, ViewDetails, ViewList,
        ViewSmallIcons, ViewMediumIcons, ViewLargeIcons, ActivateTab1, ActivateTab2, ActivateTab3, ActivateTab4,
        ActivateTab5, ActivateTab6, ActivateTab7, ActivateTab8, ActivateLastTab, DuplicateTab, FocusNextPane,
        FocusPrevPane, TogglePreview, ToggleDetailsPane, SidebarNext, SidebarPrev, SidebarOpen, SidebarExpand,
        SidebarCollapse, PinUp, PinDown, ShellMenu, PeekNextControl, PeekPreviousControl
    ]
);

pub const CONTEXT: &str = "Explorer";
pub const LIST_CONTEXT: &str = "FileList";
pub const PEEK_CONTEXT: &str = "Peek";
/// Matches DWM's Windows 11 round-corner radius, which clips Peek's native video window.
pub const PEEK_CORNER_RADIUS: f32 = 8.;pub const PEEK_HEADER_HEIGHT: f32 = 44.;
pub const PEEK_TRANSPORT_HEIGHT: f32 = 42.;
const PEEK_TRANSPORT_GRACE: Duration = Duration::from_secs(3);
/// Longest Peek waits, hidden, for a video's size before showing anyway.
const PEEK_SHOW_WAIT: Duration = media::VIDEO_SIZE_WAIT;

fn peek_control_regions(bounds: Bounds<Pixels>) -> (Bounds<Pixels>, Bounds<Pixels>) {
    let header = Bounds::new(bounds.origin, size(bounds.size.width, px(PEEK_HEADER_HEIGHT)));
    let transport = Bounds::new(
        point(bounds.left(), bounds.bottom() - px(PEEK_TRANSPORT_HEIGHT)),
        size(bounds.size.width, px(PEEK_TRANSPORT_HEIGHT)),
    );
    (header, transport)
}
pub const ROW_HEIGHT: f32 = 28.;
/// Padding inside the file pane (matches the list's px_2 / py_1).
pub const PAD_X: f32 = 8.;
pub const PAD_Y: f32 = 4.;
/// Narrowest the Name column gets before other columns shrink or hide.
pub const NAME_MIN: f32 = 180.;

/// Geometry of the file pane for a view mode: every mode is a grid (Details and List have
/// one column of full-width rows). Shared by rendering, hit testing, keyboard movement and
/// box selection so they always agree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub mode: ViewMode,
    pub cols: usize,
    pub cell_w: f32,
    pub cell_h: f32,
    pub icon: f32,
}

impl Grid {
    pub fn new(mode: ViewMode, width: f32) -> Self {
        let inner = (width - 2. * PAD_X - 12.).max(80.); // 12: scrollbar
        let (cell_w, cell_h, icon) = match mode {
            ViewMode::Details => (inner, ROW_HEIGHT, 16.),
            ViewMode::List => (inner, 24., 16.),
            ViewMode::SmallIcons => (230., 28., 16.),
            ViewMode::MediumIcons => (112., 116., 48.),
            ViewMode::LargeIcons => (164., 176., 96.),
        };
        let cols = if matches!(mode, ViewMode::Details | ViewMode::List) { 1 } else { ((inner / cell_w).floor() as usize).max(1) };
        Grid { mode, cols, cell_w, cell_h, icon }
    }

    pub fn is_grid(&self) -> bool {
        !matches!(self.mode, ViewMode::Details | ViewMode::List)
    }

    pub fn rows(&self, items: usize) -> usize {
        items.div_ceil(self.cols)
    }

    /// Cell of item `ix` in content coordinates (origin: top-left of the pane, unscrolled).
    pub fn cell(&self, ix: usize) -> Bounds<Pixels> {
        let (row, col) = (ix / self.cols, ix % self.cols);
        Bounds::new(point(px(PAD_X + col as f32 * self.cell_w), px(PAD_Y + row as f32 * self.cell_h)), size(px(self.cell_w), px(self.cell_h)))
    }

    /// The item at a content position (whole cell), if any.
    pub fn item_at(&self, p: Point<Pixels>, items: usize) -> Option<usize> {
        let (x, y) = (f32::from(p.x) - PAD_X, f32::from(p.y) - PAD_Y);
        if x < 0. || y < 0. {
            return None;
        }
        let (col, row) = ((x / self.cell_w) as usize, (y / self.cell_h) as usize);
        if col >= self.cols {
            return None;
        }
        let ix = row * self.cols + col;
        (ix < items).then_some(ix)
    }

    /// Items whose cells intersect a content rectangle (rows outside it are skipped).
    pub fn items_in(&self, r: Bounds<Pixels>, items: usize) -> Vec<usize> {
        let (top, bottom) = (f32::from(r.top()) - PAD_Y, f32::from(r.bottom()) - PAD_Y);
        let (left, right) = (f32::from(r.left()) - PAD_X, f32::from(r.right()) - PAD_X);
        if bottom < 0. || right < 0. {
            return Vec::new();
        }
        let first_row = (top.max(0.) / self.cell_h) as usize;
        let last_row = (bottom / self.cell_h) as usize;
        let first_col = (left.max(0.) / self.cell_w) as usize;
        let last_col = ((right / self.cell_w) as usize).min(self.cols - 1);
        let mut out = Vec::new();
        for row in first_row..=last_row {
            for col in first_col..=last_col {
                let ix = row * self.cols + col;
                if ix < items {
                    out.push(ix);
                }
            }
        }
        out
    }
}

/// Widths of the optional Details columns after fitting them into `width`: shown columns
/// shrink proportionally (down to a minimum) and, if that isn't enough, the least important
/// ones (Type, Date, Folder) are hidden so Name keeps [`NAME_MIN`].
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Columns {
    pub folder: Option<f32>,
    pub date: Option<f32>,
    pub kind: Option<f32>,
    pub size: Option<f32>,
    pub checkbox: bool,
}

impl Columns {
    pub fn fit(wanted: Columns, width: f32) -> Columns {
        const MIN: f32 = 56.;
        let available = (width - 2. * PAD_X - 16. - NAME_MIN - if wanted.checkbox { 24. } else { 0. }).max(0.);
        let mut c = wanted;
        // Hide in order of least importance until the minimums fit.
        for victim in 0..4 {
            let shown = [c.folder, c.date, c.kind, c.size].iter().flatten().count() as f32;
            if shown * MIN <= available {
                break;
            }
            match victim {
                0 => c.kind = None,
                1 => c.date = None,
                2 => c.folder = None,
                _ => c.size = None,
            }
        }
        let total: f32 = [c.folder, c.date, c.kind, c.size].iter().flatten().sum();
        if total > available && total > 0. {
            let k = available / total;
            let shrink = |w: Option<f32>| w.map(|w| (w * k).max(MIN));
            c = Columns { folder: shrink(c.folder), date: shrink(c.date), kind: shrink(c.kind), size: shrink(c.size), ..c };
        }
        c
    }
}

/// Box selection in progress (content coordinates).
#[derive(Clone, Debug)]
pub struct Marquee {
    pub start: Point<Pixels>,
    pub current: Point<Pixels>,
    pub base: HashSet<PathBuf>,
    pub active: bool,
}

impl Marquee {
    pub fn rect(&self) -> Bounds<Pixels> {
        let (x0, x1) = (self.start.x.min(self.current.x), self.start.x.max(self.current.x));
        let (y0, y1) = (self.start.y.min(self.current.y), self.start.y.max(self.current.y));
        Bounds::new(point(x0, y0), size(x1 - x0, y1 - y0))
    }
}

/// A sidebar tree node (lazily listed subfolders).
#[derive(Clone, Debug, Default)]
pub struct TreeNode {
    pub expanded: bool,
    pub children: Option<Result<Vec<PathBuf>, String>>,
    pub loading: bool,
}

/// Content shared by the preview pane and Peek.
#[derive(Clone, Debug)]
pub enum PreviewContent {
    Loading,
    Image { image: Arc<RenderImage>, dimensions: (u32, u32) },
    Text { text: SharedString, truncated: bool },
    Media(media::Kind),
    Folder { stats: Option<DirStats>, measuring: bool },
    Thumbnail,
    Message(String),
}

pub struct Preview {
    key: u64,
    pub entry: Arc<Entry>,
    pub content: PreviewContent,
    cancel: Arc<AtomicBool>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct Peek {
    session: u64,
    shown: bool,
    tab: u64,
    location: Location,
    path: PathBuf,
    owner: AnyWindowHandle,
    window: Option<AnyWindowHandle>,
}

pub fn bind_keys(cx: &mut App) {
    let e = Some(CONTEXT);
    let l = Some(LIST_CONTEXT);
    let peek = Some(PEEK_CONTEXT);
    let nav = Some("Explorer || Peek");
    cx.bind_keys([
        KeyBinding::new("tab", PeekNextControl, peek),
        KeyBinding::new("shift-tab", PeekPreviousControl, peek),
        KeyBinding::new("ctrl-t", NewTab, nav),
        KeyBinding::new("ctrl-w", CloseTab, nav),
        KeyBinding::new("ctrl-tab", NextTab, nav),
        KeyBinding::new("ctrl-shift-tab", PrevTab, nav),
        KeyBinding::new("alt-left", Back, nav),
        KeyBinding::new("alt-right", Forward, nav),
        KeyBinding::new("alt-up", Up, nav),
        // Backspace goes back (text inputs keep it: their own binding is deeper).
        KeyBinding::new("backspace", Back, e),
        KeyBinding::new("f5", Refresh, nav),
        KeyBinding::new("ctrl-r", Refresh, nav),
        KeyBinding::new("ctrl-l", EditPath, e),
        KeyBinding::new("alt-d", EditPath, e),
        KeyBinding::new("ctrl-h", ToggleHidden, e),
        KeyBinding::new("ctrl-n", NewWindow, e),
        KeyBinding::new("ctrl-shift-n", NewFolder, e),
        KeyBinding::new("ctrl-v", Paste, e),
        KeyBinding::new("ctrl-f", FocusFilter, e),
        KeyBinding::new("ctrl-e", FocusFilter, e),
        KeyBinding::new("ctrl-z", Undo, e),
        KeyBinding::new("ctrl-shift-t", ReopenClosedTab, e),
        KeyBinding::new("ctrl-shift-h", ShowHistory, e),
        KeyBinding::new("ctrl-1", ActivateTab1, nav),
        KeyBinding::new("ctrl-2", ActivateTab2, nav),
        KeyBinding::new("ctrl-3", ActivateTab3, nav),
        KeyBinding::new("ctrl-4", ActivateTab4, nav),
        KeyBinding::new("ctrl-5", ActivateTab5, nav),
        KeyBinding::new("ctrl-6", ActivateTab6, nav),
        KeyBinding::new("ctrl-7", ActivateTab7, nav),
        KeyBinding::new("ctrl-8", ActivateTab8, nav),
        KeyBinding::new("ctrl-9", ActivateLastTab, nav),
        KeyBinding::new("ctrl-shift-k", DuplicateTab, e),
        KeyBinding::new("f6", FocusNextPane, e),
        KeyBinding::new("shift-f6", FocusPrevPane, e),
        KeyBinding::new("alt-p", TogglePreview, e),
        KeyBinding::new("alt-shift-p", ToggleDetailsPane, e),
        KeyBinding::new("ctrl-shift-2", ViewLargeIcons, e),
        KeyBinding::new("ctrl-shift-3", ViewMediumIcons, e),
        KeyBinding::new("ctrl-shift-4", ViewSmallIcons, e),
        KeyBinding::new("ctrl-shift-5", ViewList, e),
        KeyBinding::new("ctrl-shift-6", ViewDetails, e),
        KeyBinding::new("ctrl-=", ViewLarger, e),
        KeyBinding::new("ctrl-+", ViewLarger, e),
        KeyBinding::new("ctrl--", ViewSmaller, e),
        KeyBinding::new("left", SelectLeft, l),
        KeyBinding::new("right", SelectRight, l),
        KeyBinding::new("shift-left", ExtendLeft, l),
        KeyBinding::new("shift-right", ExtendRight, l),
        KeyBinding::new("ctrl-down", CursorNext, l),
        KeyBinding::new("ctrl-up", CursorPrev, l),
        KeyBinding::new("ctrl-left", CursorLeft, l),
        KeyBinding::new("ctrl-right", CursorRight, l),
        KeyBinding::new("ctrl-home", CursorFirst, l),
        KeyBinding::new("ctrl-end", CursorLast, l),
        KeyBinding::new("ctrl-pagedown", CursorPageDown, l),
        KeyBinding::new("ctrl-pageup", CursorPageUp, l),
        KeyBinding::new("ctrl-space", ToggleCursorSelection, l),
        KeyBinding::new("ctrl-shift-f10", ShellMenu, l),
        KeyBinding::new("down", SidebarNext, Some("Sidebar")),
        KeyBinding::new("up", SidebarPrev, Some("Sidebar")),
        KeyBinding::new("enter", SidebarOpen, Some("Sidebar")),
        KeyBinding::new("right", SidebarExpand, Some("Sidebar")),
        KeyBinding::new("left", SidebarCollapse, Some("Sidebar")),
        KeyBinding::new("alt-shift-up", PinUp, Some("Sidebar")),
        KeyBinding::new("alt-shift-down", PinDown, Some("Sidebar")),
        KeyBinding::new("enter", OpenSelected, l),
        KeyBinding::new("down", SelectNext, l),
        KeyBinding::new("up", SelectPrev, l),
        KeyBinding::new("shift-down", ExtendNext, l),
        KeyBinding::new("shift-up", ExtendPrev, l),
        KeyBinding::new("home", SelectFirst, l),
        KeyBinding::new("end", SelectLast, l),
        KeyBinding::new("shift-home", ExtendFirst, l),
        KeyBinding::new("shift-end", ExtendLast, l),
        KeyBinding::new("pagedown", PageDown, l),
        KeyBinding::new("pageup", PageUp, l),
        KeyBinding::new("shift-pagedown", ExtendPageDown, l),
        KeyBinding::new("shift-pageup", ExtendPageUp, l),
        KeyBinding::new("ctrl-a", SelectAll, l),
        KeyBinding::new("escape", ClearSelection, l),
        KeyBinding::new("f2", Rename, l),
        KeyBinding::new("delete", Delete, l),
        KeyBinding::new("shift-delete", DeletePermanently, l),
        KeyBinding::new("ctrl-c", Copy, l),
        KeyBinding::new("ctrl-x", Cut, l),
        KeyBinding::new("ctrl-shift-c", CopyPath, l),
        KeyBinding::new("alt-enter", Properties, l),
        KeyBinding::new("shift-f10", ContextMenu, l),
        KeyBinding::new("down", CompletionNext, Some("PathBar > Input")),
        KeyBinding::new("up", CompletionPrev, Some("PathBar > Input")),
        KeyBinding::new("tab", AcceptCompletion, Some("PathBar > Input")),
        KeyBinding::new("escape", CancelEdit, Some("PathBar > Input")),
        KeyBinding::new("escape", ClearFilter, Some("FilterBox > Input")),
        KeyBinding::new("down", FocusList, Some("FilterBox > Input")),
        KeyBinding::new("escape", CancelRename, Some("RenameBox > Input")),
        KeyBinding::new("down", MenuNext, Some("Menu")),
        KeyBinding::new("up", MenuPrev, Some("Menu")),
        KeyBinding::new("enter", MenuConfirm, Some("Menu")),
        KeyBinding::new("space", MenuConfirm, Some("Menu")),
        KeyBinding::new("escape", MenuClose, Some("Menu")),
        KeyBinding::new("escape", DialogCancel, Some("Dialog")),
    ]);
}

// ---- state types ------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ViewState {
    pub selected: Vec<PathBuf>,
    pub cursor: Option<PathBuf>,
    pub scroll: Option<Point<Pixels>>,
}

#[derive(Clone)]
pub struct HistoryEntry {
    pub location: Location,
    pub view: ViewState,
    /// Search results kept so going back doesn't re-run (and lose the place in) a search.
    pub cache: Option<SearchCache>,
}

/// A finished (or stopped) search, kept in history.
#[derive(Clone)]
pub struct SearchCache {
    pub all: Vec<Arc<Entry>>,
    pub info: SearchInfo,
}

/// State of a recursive search, shown above its results.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchInfo {
    pub state: SearchState,
    pub current: Option<PathBuf>,
    pub skipped: Vec<(PathBuf, String)>,
    pub skipped_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchState {
    #[default]
    Running,
    Finished,
    Stopped,
}

/// A closed tab, enough to reopen it where it was.
#[derive(Clone)]
pub struct ClosedTab {
    pub location: Location,
    pub back: Vec<HistoryEntry>,
    pub forward: Vec<HistoryEntry>,
    pub filter: String,
    pub view: ViewState,
    pub cache: Option<SearchCache>,
}

pub struct Tab {
    pub id: u64,
    pub location: Location,
    pub back: Vec<HistoryEntry>,
    pub forward: Vec<HistoryEntry>,
    /// Sorted, unfiltered listing (entries are shared, so filtering never copies them).
    pub all: Vec<Arc<Entry>>,
    /// What's shown (after the filter).
    pub entries: Vec<Arc<Entry>>,
    pub filter: String,
    query: fs::Query,
    /// View and sort for this tab's folder (remembered per folder).
    pub mode: ViewMode,
    pub sort: SortKey,
    pub ascending: bool,
    pub search: Option<SearchInfo>,
    /// Items per row in the current layout (set while rendering).
    pub cols: usize,
    /// The watcher may watch this folder (it was listed successfully).
    pub watchable: bool,
    /// Show batches as they arrive (fresh loads); refreshes swap in the result at the end.
    progressive: bool,
    /// Items read so far by the current load.
    pub loaded_count: usize,
    pub error: Option<String>,
    pub loading: bool,
    pub loading_since: Instant,
    pub partial: bool,
    pub generation: u64,
    pub cancel: Arc<AtomicBool>,
    pub selected: HashSet<PathBuf>,
    pub cursor: Option<PathBuf>,
    pub anchor: Option<PathBuf>,
    pub pending_view: Option<ViewState>,
    pub scroll: UniformListScrollHandle,
}

impl Tab {
    fn new(id: u64, location: Location) -> Self {
        Self {
            id,
            location,
            back: Vec::new(),
            forward: Vec::new(),
            all: Vec::new(),
            entries: Vec::new(),
            filter: String::new(),
            query: fs::Query::default(),
            mode: ViewMode::Details,
            sort: SortKey::Name,
            ascending: true,
            search: None,
            cols: 1,
            watchable: false,
            progressive: true,
            loaded_count: 0,
            error: None,
            loading: false,
            loading_since: Instant::now(),
            partial: false,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            pending_view: None,
            scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn index_of(&self, p: &Path) -> Option<usize> {
        self.entries.iter().position(|e| e.path == p)
    }

    pub fn cursor_ix(&self) -> Option<usize> {
        self.cursor.as_deref().and_then(|c| self.index_of(c))
    }

    pub fn show_loading(&self) -> bool {
        self.loading && (matches!(self.location, Location::Search { .. }) || self.loading_since.elapsed() >= Duration::from_millis(300))
    }

    pub fn scroll_offset(&self) -> Point<Pixels> {
        self.scroll.0.borrow().base_handle.offset()
    }

    fn history_entry(&self) -> HistoryEntry {
        let cache = match (&self.location, &self.search) {
            (Location::Search { .. }, Some(info)) if !self.loading => Some(SearchCache { all: self.all.clone(), info: info.clone() }),
            _ => None,
        };
        HistoryEntry { location: self.location.clone(), view: self.capture_view(), cache }
    }

    pub fn capture_view(&self) -> ViewState {
        ViewState {
            selected: self.selected.iter().cloned().collect(),
            cursor: self.cursor.clone(),
            scroll: Some(self.scroll_offset()),
        }
    }

    fn set_filter(&mut self, text: String) {
        self.query = fs::Query::parse(&text);
        self.filter = text;
        self.refilter();
    }

    /// Appends streamed entries without re-filtering everything.
    fn append(&mut self, batch: Vec<Arc<Entry>>) {
        for e in batch {
            if self.query.is_empty() || self.query.matches(&e) {
                self.entries.push(e.clone());
            }
            self.all.push(e);
        }
    }

    fn refilter(&mut self) {
        self.entries = if self.query.is_empty() {
            self.all.clone()
        } else {
            self.all.iter().filter(|e| self.query.matches(e)).cloned().collect()
        };
        let visible: HashSet<&PathBuf> = self.entries.iter().map(|e| &e.path).collect();
        self.selected.retain(|p| visible.contains(p));
        if self.cursor.as_ref().is_some_and(|c| !visible.contains(c)) {
            self.cursor = None;
        }
    }
}

pub type Handler = Rc<dyn Fn(&mut Explorer, &mut Window, &mut Context<Explorer>)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CursorMove {
    Select,
    Extend,
    Only,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Down,
    Up,
    Left,
    Right,
    First,
    Last,
    PageDown,
    PageUp,
}

pub enum MenuItem {
    Action {
        label: String,
        shortcut: Option<&'static str>,
        enabled: bool,
        checked: Option<bool>,
        danger: bool,
        handler: Handler,
    },
    Separator,
}

pub fn item(label: impl Into<String>, handler: impl Fn(&mut Explorer, &mut Window, &mut Context<Explorer>) + 'static) -> MenuItem {
    MenuItem::Action {
        label: label.into(),
        shortcut: None,
        enabled: true,
        checked: None,
        danger: false,
        handler: Rc::new(handler),
    }
}

impl MenuItem {
    fn key(mut self, k: &'static str) -> Self {
        if let MenuItem::Action { shortcut, .. } = &mut self {
            *shortcut = Some(k);
        }
        self
    }
    fn enabled(mut self, on: bool) -> Self {
        if let MenuItem::Action { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }
    fn checked(mut self, on: bool) -> Self {
        if let MenuItem::Action { checked, .. } = &mut self {
            *checked = Some(on);
        }
        self
    }
    fn danger(mut self) -> Self {
        if let MenuItem::Action { danger, .. } = &mut self {
            *danger = true;
        }
        self
    }
    pub fn is_enabled(&self) -> bool {
        matches!(self, MenuItem::Action { enabled: true, .. })
    }
}

pub struct Menu {
    pub label: String,
    pub position: Point<Pixels>,
    pub items: Vec<MenuItem>,
    pub highlighted: Option<usize>,
}

pub struct PropsInfo {
    pub key: u64,
    pub title: String,
    pub icon: &'static str,
    pub rows: Vec<(String, String)>,
    pub paths: Vec<PathBuf>,
    pub stats: Option<DirStats>,
    pub needs_stats: bool,
    pub cancel: Arc<AtomicBool>,
}

pub enum Modal {
    Confirm {
        title: String,
        message: String,
        confirm: String,
        danger: bool,
        on_confirm: Handler,
    },
    Conflict {
        op_id: u64,
        conflict: ops::Conflict,
        apply_all: bool,
    },
    Properties(PropsInfo),
    History,
    Results {
        title: String,
        results: Vec<ops::ItemResult>,
    },
}

pub struct OpEntry {
    pub op: Operation,
    pub status: ops::Status,
    pub finished_at: Option<Instant>,
    pub summary: Option<(String, bool)>,
    /// Clipboard sequence number when a cut was pasted; cleanup only if unchanged since.
    clip_seq: Option<u32>,
    /// Whether finishing this operation adds an undo step (undo operations don't).
    record_undo: bool,
    /// Last announced quarter of progress.
    announced: u8,
    /// When the operation started (to find recycled items for restore).
    pub started: std::time::SystemTime,
}

/// A finished operation kept for the History dialog (retry / details), saved across restarts.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct HistoryRecord {
    pub title: String,
    pub when: String,
    pub kind: Kind,
    pub dest: Option<PathBuf>,
    pub results: Vec<ops::ItemResult>,
    pub details: Vec<ops::ItemResult>,
}

impl HistoryRecord {
    /// Top-level items that didn't fully succeed and can be tried again.
    pub fn retryable(&self) -> Vec<PathBuf> {
        if self.kind == Kind::Undo {
            return Vec::new();
        }
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Failed(_) | Outcome::Partial(_) | Outcome::Cancelled))
            .filter(|r| r.source.symlink_metadata().is_ok())
            .map(|r| r.source.clone())
            .collect()
    }
}

/// Something Ctrl+Z can reverse.
#[derive(Clone, Debug)]
pub enum UndoStep {
    Rename { from: PathBuf, to: PathBuf },
    NewFolder { path: PathBuf },
    /// A finished copy / move, reversed precisely from its recorded effects.
    Transfer { kind: Kind, effects: Vec<ops::Effect> },
    /// A new empty file (removed only if still empty and unchanged).
    NewFile { path: PathBuf, stamp: ops::Stamp },
    /// Items sent to the Recycle Bin at or after `since`; undo restores them.
    Recycle { originals: Vec<PathBuf>, since: std::time::SystemTime },
}

impl UndoStep {
    pub fn describe(&self) -> String {
        let n = |v: usize| format!("{v} item{}", if v == 1 { "" } else { "s" });
        match self {
            UndoStep::Rename { to, .. } => format!("rename of \"{}\"", to.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()),
            UndoStep::NewFolder { path } => format!("new folder \"{}\"", path.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()),
            UndoStep::NewFile { path, .. } => format!("new file \"{}\"", path.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()),
            UndoStep::Recycle { originals, .. } => format!("delete of {}", n(originals.len())),
            UndoStep::Transfer { kind, effects } => {
                let count = effects.iter().filter(|e| !matches!(e, ops::Effect::MergedDir { .. })).count();
                format!("{} of {}", if *kind == Kind::Copy { "copy" } else { "move" }, n(count))
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Notice {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

#[derive(Clone)]
pub struct Renaming {
    pub path: PathBuf,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResizeTarget {
    Sidebar,
    Date,
    Type,
    Size,
    Folder,
}

pub struct Resize {
    pub target: ResizeTarget,
    pub start_x: Pixels,
    pub start_value: f32,
}

#[derive(Clone, PartialEq)]
pub struct DropHint {
    pub target: PathBuf,
    pub text: String,
    pub ok: bool,
    pub position: Point<Pixels>,
}

/// Items dragged inside Ferrule.
#[derive(Clone)]
pub struct DraggedItems {
    pub paths: Vec<PathBuf>,
}

pub struct DragChip {
    pub text: String,
}

impl Render for DragChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::ActiveTheme;
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .bg(cx.theme().secondary)
            .border_1()
            .border_color(cx.theme().border)
            .text_color(cx.theme().foreground)
            .child(self.text.clone())
    }
}

enum Msg {
    /// Entries streamed while a folder or search is loading (`dir`/`skipped`: search progress).
    Batch { tab: u64, generation: u64, entries: Vec<Entry>, dir: Option<PathBuf>, skipped: usize },
    /// The finished, sorted listing (`bool` = completed, not stopped).
    Listed { tab: u64, generation: u64, result: Result<(Vec<Entry>, bool), String> },
    /// A finished recursive search.
    Searched { tab: u64, generation: u64, outcome: fs::SearchOutcome },
    /// Recycle Bin contents for Recycle Bin tabs.
    Recycled { tab: u64, generation: u64, items: Vec<shell::RecycledItem> },
    /// Subfolders of `dir`, for a breadcrumb or sidebar tree.
    Children { dir: PathBuf, list: Result<Vec<PathBuf>, String>, menu_at: Option<Point<Pixels>> },
    ShellMenuDone { result: Result<Option<String>, String>, paths: Vec<PathBuf> },
    Preview { key: u64, content: PreviewContent },
    RestoreDone { results: Vec<(PathBuf, Result<PathBuf, String>)> },
    Completions { generation: u64, list: Vec<String> },
    TypedPath { generation: u64, raw: String, path: PathBuf, result: Result<bool, String> },
    Drives(Vec<DriveInfo>),
    FsChanged(Vec<PathBuf>),
    Notice(String, bool),
    PropsStats { key: u64, stats: DirStats },
    DragOutDone,
}

pub struct Explorer {
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_tab_id: u64,
    pub focus: FocusHandle,
    pub list_focus: FocusHandle,
    pub menu_focus: FocusHandle,
    pub dialog_focus: FocusHandle,
    pub path_input: Entity<InputState>,
    pub editing_path: bool,
    pub completions: Vec<String>,
    pub completion_ix: Option<usize>,
    suppress_path_change: bool,
    pub filter_input: Entity<InputState>,
    suppress_filter_change: bool,
    pub rename_input: Entity<InputState>,
    pub renaming: Option<Renaming>,
    pub drives: Vec<DriveInfo>,
    drives_loaded: bool,
    drive_mask: u32,
    last_drive_poll: Instant,
    last_drive_refresh: Instant,
    pub ops: Vec<OpEntry>,
    pub menu: Option<Menu>,
    pub modal: Option<Modal>,
    pub notice: Option<Notice>,
    pub announcement: String,
    pub cut_paths: HashSet<PathBuf>,
    type_buffer: String,
    type_time: Instant,
    pub drop_hint: Option<DropHint>,
    hint_next: Option<DropHint>,
    hint_cache: Option<(PathBuf, (bool, bool, bool), Result<Kind, String>)>,
    pub resizing: Option<Resize>,
    /// Move keyboard focus into the dialog on the next render (dialogs opened from the ticker).
    pub focus_dialog: bool,
    pub list_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Right edge of the Name column in Details (content x): box selection starts beyond it.
    pub name_end: Cell<f32>,
    /// Where name text starts in a Details / List row (content x).
    pub name_start: Cell<f32>,
    /// The file list has keyboard focus (cursor ring shown).
    pub list_focus_visible: Cell<bool>,
    pub tab_scroll: ScrollHandle,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    listing_tx: async_channel::Sender<Msg>,
    watcher: Option<notify::RecommendedWatcher>,
    watched: HashSet<PathBuf>,
    pending_changes: HashMap<PathBuf, (Instant, Instant)>,
    completion_gen: u64,
    typed_gen: u64,
    pub history: Vec<HistoryRecord>,
    pub undo_stack: Vec<UndoStep>,
    closed_tabs: Vec<ClosedTab>,
    pub icons: std::cell::RefCell<icons::Icons>,
    /// Window scale factor at the last render (for device-pixel icon sizes).
    pub scale: Cell<f32>,
    pub marquee: Option<Marquee>,
    suppress_click_until: Option<Instant>,
    wheel_accum: f32,
    pub tree: HashMap<PathBuf, TreeNode>,
    pub sidebar_focus: FocusHandle,
    /// Keyboard position in the sidebar (index into `sidebar_targets()`).
    pub sidebar_cursor: usize,
    pub preview: Option<Preview>,
    next_preview_key: u64,
    preview_jobs: Option<async_channel::Sender<Option<PreviewJob>>>,
    preview_image: Option<Arc<RenderImage>>,
    peek: Option<Peek>,
    next_peek_session: u64,
    /// Hidden Peek window kept for reuse, with its HWND.
    peek_window: Option<(WindowHandle<crate::view::PeekWindow>, isize)>,
    pub peek_focus: FocusHandle,
    pub peek_controls: [FocusHandle; 8],
    pub peek_scroll: ScrollHandle,
    pub peek_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub peek_header_hovered: bool,
    pub peek_transport_hovered: bool,
    pub peek_transport_until: Option<Instant>,
    pub peek_playback: Option<media::Playback>,
    pub peek_media_status: media::Status,
    /// Items found in the Recycle Bin (for its tab), keyed by their `$R` path.
    pub recycled: HashMap<PathBuf, shell::RecycledItem>,
    close_when_idle: bool,
    close_confirmed: bool,
    /// Enter that committed an inline rename must not also open the item.
    swallow_enter_until: Option<Instant>,
    pending_typed: Option<(String, PathBuf, Result<bool, String>)>,
    applied: fs::Visibility,
    next_props_key: u64,
    _subscriptions: Vec<Subscription>,
    _ticker: Task<()>,
    _listing_receiver: Task<()>,
}

impl Explorer {
    pub fn new(location: Location, select: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_tabs(vec![location], 0, select, window, cx)
    }

    /// Opens a window with several tabs (session restore); `select` applies to the active one.
    pub fn with_tabs(
        locations: Vec<Location>,
        active: usize,
        select: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_input = cx.new(|cx| InputState::new(window, cx).placeholder("Type a path, %VARIABLE% or \\\\server"));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter (Enter: search subfolders)"));
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let owner = window.window_handle();
        let subscribe_input = |input: &Entity<InputState>,
                               handler: fn(&mut Self, &Entity<InputState>, &InputEvent, &mut Window, &mut Context<Self>),
                               cx: &mut Context<Self>| {
            let explorer = cx.weak_entity();
            cx.subscribe(input, move |_, input, event: &InputEvent, cx| {
                let event = event.clone();
                let explorer = explorer.clone();
                cx.defer(move |cx| {
                    let _ = owner.update(cx, |_, window, cx| {
                        let _ = explorer.update(cx, |this, cx| handler(this, &input, &event, window, cx));
                    });
                });
            })
        };
        let subscriptions = vec![
            subscribe_input(&path_input, Self::on_path_input_event, cx),
            subscribe_input(&filter_input, Self::on_filter_input_event, cx),
            subscribe_input(&rename_input, Self::on_rename_input_event, cx),
            cx.observe_global::<Prefs>(Self::on_prefs_changed),
            // Follow Windows' light / dark setting when the theme is "System".
            cx.observe_window_appearance(window, |_, window, cx| {
                if cx.global::<Prefs>().theme == ThemePref::System {
                    gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
                }
            }),
        ];
        let (tx, rx) = mpsc::channel();
        let (listing_tx, listing_rx) = async_channel::unbounded();
        let listing_receiver = cx.spawn(async move |this, cx| {
            while let Ok(first) = listing_rx.recv().await {
                if owner.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.handle_msg(first, window, cx);
                        while let Ok(msg) = listing_rx.try_recv() {
                            this.handle_msg(msg, window, cx);
                        }
                        cx.notify();
                    })
                }).ok().and_then(Result::ok).is_none() {
                    break;
                }
            }
        });
        let watcher_tx = tx.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let mut dirs = Vec::new();
                for p in event.paths {
                    if let Some(parent) = p.parent() {
                        dirs.push(parent.to_path_buf());
                    }
                    dirs.push(p);
                }
                let _ = watcher_tx.send(Msg::FsChanged(dirs));
            }
        })
        .ok();
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(80)).await;
                if owner.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| this.tick(window, cx))
                }).ok().and_then(Result::ok).is_none() {
                    break;
                }
            }
        });
        let list_focus = cx.focus_handle().tab_stop(true);
        let prefs = cx.global::<Prefs>();
        let applied = prefs.visibility();
        let mut this = Self {
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            focus: cx.focus_handle(),
            list_focus,
            menu_focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),
            path_input,
            editing_path: false,
            completions: Vec::new(),
            completion_ix: None,
            suppress_path_change: false,
            filter_input,
            suppress_filter_change: false,
            rename_input,
            renaming: None,
            drives: Vec::new(),
            drives_loaded: false,
            drive_mask: win::logical_drive_mask(),
            last_drive_poll: Instant::now(),
            last_drive_refresh: Instant::now(),
            ops: Vec::new(),
            menu: None,
            modal: None,
            notice: None,
            announcement: String::new(),
            cut_paths: HashSet::new(),
            type_buffer: String::new(),
            type_time: Instant::now(),
            drop_hint: None,
            hint_next: None,
            hint_cache: None,
            resizing: None,
            focus_dialog: false,
            list_bounds: Rc::new(Cell::new(Bounds::default())),
            name_end: Cell::new(400.),
            name_start: Cell::new(16.),
            list_focus_visible: Cell::new(false),
            tab_scroll: ScrollHandle::new(),
            tx,
            rx,
            listing_tx,
            watcher,
            watched: HashSet::new(),
            pending_changes: HashMap::new(),
            completion_gen: 0,
            typed_gen: 0,
            history: load_history(),
            undo_stack: Vec::new(),
            closed_tabs: Vec::new(),
            icons: std::cell::RefCell::new(icons::Icons::new()),
            scale: Cell::new(window.scale_factor()),
            marquee: None,
            suppress_click_until: None,
            wheel_accum: 0.,
            tree: HashMap::new(),
            sidebar_focus: cx.focus_handle().tab_stop(true),
            sidebar_cursor: 0,
            preview: None,
            next_preview_key: 1,
            preview_jobs: None,
            preview_image: None,
            peek: None,
            next_peek_session: 1,
            peek_window: None,
            peek_focus: cx.focus_handle(),
            peek_controls: std::array::from_fn(|_| cx.focus_handle()),
            peek_scroll: ScrollHandle::new(),
            peek_bounds: Rc::new(Cell::new(None)),
            peek_header_hovered: false,
            peek_transport_hovered: false,
            peek_transport_until: None,
            peek_playback: None,
            peek_media_status: media::Status::default(),
            recycled: HashMap::new(),
            close_when_idle: false,
            close_confirmed: false,
            swallow_enter_until: None,
            pending_typed: None,
            applied,
            next_props_key: 1,
            _subscriptions: subscriptions,
            _ticker: ticker,
            _listing_receiver: listing_receiver,
        };
        this.refresh_drives();
        let active = active.min(locations.len().saturating_sub(1));
        for (i, loc) in locations.into_iter().enumerate() {
            this.open_tab(loc, if i == active { select.clone() } else { None }, cx);
        }
        if this.tabs.is_empty() {
            this.open_tab(Location::ThisPc, None, cx);
        }
        this.active = active.min(this.tabs.len() - 1);
        window.focus(&this.list_focus, cx);
        // Running transfers keep the window open until the user decides.
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close(window, cx)).unwrap_or(true)
        });
        // Build Peek's window ahead of time so the first Space press doesn't pay for it.
        cx.on_next_frame(window, |_, window, cx| {
            let explorer = cx.entity();
            let owner = win::native_window_id(window);
            let display = window.display(cx).map(|display| display.id());
            cx.defer(move |cx| {
                Self::create_peek_window(&explorer, owner, display, cx);
            });
        });
        this
    }

    fn running_ops(&self) -> usize {
        self.ops.iter().filter(|e| e.finished_at.is_none()).count()
    }

    /// Asks before closing a window that still has operations running.
    pub fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.dismiss_peek_window(cx);
        if self.close_confirmed {
            return true;
        }
        let running = self.running_ops();
        if running == 0 {
            self.save_session(cx);
            self.save_placement(window, cx);
            return true;
        }
        let on_confirm: Handler = Rc::new(|this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            for e in &this.ops {
                if e.finished_at.is_none() {
                    e.op.cancel();
                }
            }
            this.close_when_idle = true;
            this.announce("Cancelling operations, then closing…");
            cx.notify();
        });
        self.open_modal(
            Modal::Confirm {
                title: "Operations are still running".into(),
                message: format!(
                    "{running} file operation{} still running in this window. Closing cancels {}; items already finished stay where they are.",
                    if running == 1 { " is" } else { "s are" },
                    if running == 1 { "it" } else { "them" }
                ),
                confirm: "Cancel and close".into(),
                danger: true,
                on_confirm,
            },
            window,
            cx,
        );
        false
    }

    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_close(window, cx) {
            self.close_confirmed = true;
            window.remove_window();
        }
    }

    /// Remembers this window's tabs (every kind, in order, with the active one) for the
    /// next start. Always written, so a session that is only "This PC" doesn't revive
    /// older folder tabs.
    pub fn save_session(&self, cx: &mut Context<Self>) {
        let locations: Vec<Location> = self.tabs.iter().map(|t| t.location.clone()).collect();
        let mut probe = cx.global::<Prefs>().clone();
        probe.set_session(&locations, self.active);
        if probe.session == cx.global::<Prefs>().session && probe.session_active == cx.global::<Prefs>().session_active
            && cx.global::<Prefs>().session_tabs.is_empty()
        {
            return;
        }
        cx.update_global::<Prefs, _>(|p, _| p.set_session(&locations, self.active));
        cx.global::<Prefs>().save();
    }

    /// Remembers the window position / size / maximized state.
    pub fn save_placement(&self, window: &Window, cx: &mut Context<Self>) {
        let (b, maximized) = match window.window_bounds() {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => (b, true),
        };
        let placement = crate::prefs::WindowPlacement {
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            width: f32::from(b.size.width),
            height: f32::from(b.size.height),
            maximized,
        };
        if cx.global::<Prefs>().window != Some(placement) {
            cx.update_global::<Prefs, _>(|p, _| p.window = Some(placement));
            cx.global::<Prefs>().save();
        }
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub fn prefs<'a>(&self, cx: &'a App) -> &'a Prefs {
        cx.global::<Prefs>()
    }

    pub fn update_prefs(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Prefs)) {
        cx.update_global::<Prefs, _>(|p, _| f(p));
        cx.global::<Prefs>().save();
        cx.notify();
    }

    pub fn ui_blocked(&self) -> bool {
        self.modal.is_some()
    }

    /// Keys typed into the inline rename box (or behind a dialog) must not act on the list.
    pub fn list_keys_blocked(&self) -> bool {
        self.modal.is_some() || self.renaming.is_some()
    }

    pub fn announce(&mut self, text: impl Into<String>) {
        self.announcement = text.into();
    }

    pub fn notify_user(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        self.announcement = text.clone();
        self.notice = Some(Notice { text, error, at: Instant::now() });
    }

    // ---- background messages ---------------------------------------------------------

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.icons.borrow_mut().pump(window, cx);
        if let Some(peek_window) = self.peek.as_ref().and_then(|peek| peek.window) {
            let _ = peek_window.update(cx, |_, window, cx| {
                if self.tick_peek(window, cx) { window.refresh(); }
            });
        }
        self.tick_explorer(window, cx, changed);
    }

    /// Copies the playback thread's latest status; true when it changed.
    pub fn sync_peek_media_status(&mut self) -> bool {
        let Some(status) = self.peek_playback.as_ref().map(|playback| playback.status()) else { return false };
        if status == self.peek_media_status {
            return false;
        }
        if status.ready && !self.peek_media_status.ready {
            self.peek_transport_until = Some(Instant::now() + PEEK_TRANSPORT_GRACE);
        }
        self.peek_media_status = status;
        true
    }

    fn tick_peek(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let mut changed = false;
        // The native video child can receive pointer messages instead of GPUI.
        let (header_hovered, transport_hovered) = self.peek_bounds.get().filter(|_| self.peek.is_some())
            .map_or((false, false), |bounds| {
                let (header, transport) = peek_control_regions(bounds);
                (win::pointer_over_client(window, header), win::pointer_over_client(window, transport))
            });
        if (header_hovered, transport_hovered) != (self.peek_header_hovered, self.peek_transport_hovered) {
            self.peek_header_hovered = header_hovered;
            self.peek_transport_hovered = transport_hovered;
            changed = true;
        }
        if self.peek_transport_until.is_some_and(|until| Instant::now() >= until) {
            self.peek_transport_until = None;
            changed = true;
        }
        changed |= self.sync_peek_media_status();
        if self.peek.is_some() && !window.last_input_was_keyboard() {
            let hidden_header_focus = !header_hovered && self.peek_controls[..4].iter().any(|control| control.is_focused(window));
            let hidden_transport_focus = !transport_hovered && self.peek_transport_until.is_none()
                && self.peek_controls[4..].iter().any(|control| control.is_focused(window));
            if hidden_header_focus || hidden_transport_focus {
                window.focus(&self.peek_focus, cx);
                changed = true;
            }
        }
        changed
    }

    fn tick_explorer(&mut self, window: &mut Window, cx: &mut Context<Self>, mut changed: bool) {
        // A resize whose mouse-up we didn't see (released over another element or outside).
        if self.resizing.is_some() && !win::left_button_down() {
            self.end_resize(cx);
        }
        if let Some((raw, path, result)) = self.pending_typed.take() {
            self.finish_typed_path(raw, path, result, window, cx);
            changed = true;
        }
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_msg(msg, window, cx);
            changed = true;
        }
        if self.marquee.as_ref().is_some_and(|m| m.active) && !win::left_button_down() {
            self.end_marquee(cx);
        }

        let now = Instant::now();
        // Reload after 250 ms of quiet, but at least once a second during constant churn.
        let ready: Vec<PathBuf> = self
            .pending_changes
            .iter()
            .filter(|(_, (first, last))| {
                now.duration_since(*last) > Duration::from_millis(250) || now.duration_since(*first) > Duration::from_secs(1)
            })
            .map(|(p, _)| p.clone())
            .collect();
        if !ready.is_empty() {
            for p in &ready {
                self.pending_changes.remove(p);
            }
            let affected: Vec<usize> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, t)| t.location.dir().is_some_and(|d| ready.iter().any(|r| fs::same_path(r, d))))
                .map(|(i, _)| i)
                .collect();
            for ix in affected {
                self.reload_tab(ix, true, cx);
            }
            for p in &ready {
                self.icons.borrow_mut().invalidate_dir(p);
                if let Some(node) = self.tree.get_mut(p) {
                    if node.expanded {
                        node.children = None;
                    }
                }
            }
            self.refresh_tree(cx);
            changed = true;
        }

        if now.duration_since(self.last_drive_poll) > Duration::from_millis(1500) {
            self.last_drive_poll = now;
            let mask = win::logical_drive_mask();
            if mask != self.drive_mask {
                let added = mask & !self.drive_mask;
                let removed = self.drive_mask & !mask;
                self.drive_mask = mask;
                let letters = |m: u32| {
                    (0..26u8)
                        .filter(|i| m & (1 << i) != 0)
                        .map(|i| format!("{}:", (b'A' + i) as char))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if added != 0 {
                    self.announce(format!("Drive connected: {}", letters(added)));
                }
                if removed != 0 {
                    self.announce(format!("Drive removed: {}", letters(removed)));
                }
                self.refresh_drives();
            } else if now.duration_since(self.last_drive_refresh) > Duration::from_secs(20) {
                self.refresh_drives();
            }
        }

        // Operations: progress, conflicts, completion.
        let mut finished = Vec::new();
        let mut progress_note = None;
        for (i, entry) in self.ops.iter_mut().enumerate() {
            if entry.finished_at.is_some() {
                continue;
            }
            entry.status = entry.op.snapshot();
            changed = true;
            let quarter = (entry.status.fraction() * 4.0) as u8;
            if quarter > entry.announced && quarter < 4 && !entry.status.preparing {
                entry.announced = quarter;
                progress_note = Some(format!("{}: {}%", entry.op.label(), quarter as u32 * 25));
            }
            if entry.status.finished {
                entry.finished_at = Some(now);
                finished.push(i);
            }
        }
        if let Some(note) = progress_note {
            self.announce(note);
        }
        for i in finished {
            self.on_op_finished(i, cx);
        }
        if self.close_when_idle && self.running_ops() == 0 {
            self.close_when_idle = false;
            self.close_confirmed = true;
            self.save_session(cx);
            self.save_placement(window, cx);
            window.remove_window();
            return;
        }
        if self.modal.is_none() {
            if let Some(entry) = self.ops.iter().find(|e| e.status.conflict.is_some() && e.finished_at.is_none()) {
                self.modal = Some(Modal::Conflict {
                    op_id: entry.op.id,
                    conflict: entry.status.conflict.clone().unwrap(),
                    apply_all: false,
                });
                self.focus_dialog = true;
                self.announce("An item with the same name already exists. Choose Replace, Keep both or Skip.");
                changed = true;
            }
        }
        let before = self.ops.len();
        self.ops.retain(|e| {
            !(e.summary.as_ref().is_some_and(|(_, problems)| !problems)
                && e.finished_at.is_some_and(|t| now.duration_since(t) > Duration::from_secs(6)))
        });
        changed |= before != self.ops.len();

        if let Some(n) = &self.notice {
            if !n.error && now.duration_since(n.at) > Duration::from_secs(6) {
                self.notice = None;
                changed = true;
            }
        }
        if self.tabs.iter().any(|t| t.loading) {
            changed = true; // keep the loading indicator ticking
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_msg(&mut self, msg: Msg, window: &mut Window, cx: &mut Context<Self>) {
        match msg {
            Msg::Batch { tab, generation, entries, dir, skipped } => {
                let Some(ix) = self.tabs.iter().position(|t| t.id == tab && t.generation == generation) else { return };
                let t = &mut self.tabs[ix];
                t.loaded_count += entries.len();
                if t.progressive {
                    t.append(entries.into_iter().map(Arc::new).collect());
                }
                if let (Some(dir), Some(info)) = (dir, t.search.as_mut()) {
                    info.current = Some(dir);
                    info.skipped_count = skipped;
                }
            }
            Msg::Searched { tab, generation, outcome } => {
                let Some(ix) = self.tabs.iter().position(|t| t.id == tab && t.generation == generation) else { return };
                let fs::SearchOutcome { entries, completed, skipped, skipped_count } = outcome;
                self.apply_listing(ix, entries.into_iter().map(Arc::new).collect(), !completed, true, cx);
                let t = &mut self.tabs[ix];
                t.search = Some(SearchInfo {
                    state: if completed { SearchState::Finished } else { SearchState::Stopped },
                    current: None,
                    skipped,
                    skipped_count,
                });
                let text = search_summary(t);
                if ix == self.active {
                    self.announce(text);
                }
            }
            Msg::Recycled { tab, generation, items } => {
                let Some(ix) = self.tabs.iter().position(|t| t.id == tab && t.generation == generation) else { return };
                let entries: Vec<Arc<Entry>> = items.iter().map(|i| Arc::new(recycled_entry(i))).collect();
                self.recycled = items.into_iter().map(|i| (i.data.clone(), i)).collect();
                self.apply_listing(ix, entries, false, false, cx);
            }
            Msg::Children { dir, list, menu_at } => {
                if let Some(pos) = menu_at {
                    self.open_children_menu(dir, list, pos, window, cx);
                } else {
                    let node = self.tree.entry(dir).or_default();
                    node.loading = false;
                    node.children = Some(list);
                }
            }
            Msg::ShellMenuDone { result, paths } => match result {
                Ok(Some(verb)) if verb == "rename" => {
                    if let Some(p) = paths.first().cloned() {
                        self.start_rename(p, window, cx);
                    }
                }
                Ok(_) => {
                    let ix = self.active;
                    self.reload_tab(ix, true, cx);
                }
                Err(e) => self.notify_user(e, true),
            },
            Msg::Preview { key, content } => {
                if let Some(p) = &mut self.preview {
                    if p.key == key {
                        p.content = content;
                    }
                }
            }
            Msg::RestoreDone { results } => self.finish_restore(results, cx),
            Msg::Listed { tab, generation, result } => {
                let Some(ix) = self.tabs.iter().position(|t| t.id == tab && t.generation == generation) else { return };
                match result {
                    Ok((entries, completed)) => {
                        self.apply_listing(ix, entries.into_iter().map(Arc::new).collect(), !completed, true, cx);
                        if !self.tabs[ix].watchable {
                            self.tabs[ix].watchable = true;
                            self.sync_watches();
                        }
                    }
                    Err(e) => {
                        let t = &mut self.tabs[ix];
                        t.loading = false;
                        t.all.clear();
                        t.entries.clear();
                        t.error = Some(e.clone());
                        if ix == self.active {
                            self.announce(e);
                        }
                    }
                }
            }
            Msg::Completions { generation, list } => {
                if generation == self.completion_gen && self.editing_path {
                    self.completions = list;
                    self.completion_ix = None;
                }
            }
            Msg::TypedPath { generation, raw, path, result } => {
                if generation == self.typed_gen {
                    self.pending_typed = Some((raw, path, result));
                }
            }
            Msg::Drives(drives) => {
                self.drives = drives;
                self.drives_loaded = true;
                self.last_drive_refresh = Instant::now();
                let this_pc: Vec<usize> =
                    self.tabs.iter().enumerate().filter(|(_, t)| t.location == Location::ThisPc).map(|(i, _)| i).collect();
                for ix in this_pc {
                    let entries = fs::drive_entries(&self.drives).into_iter().map(Arc::new).collect();
                    if self.tabs[ix].pending_view.is_none() {
                        let v = self.tabs[ix].capture_view();
                        self.tabs[ix].pending_view = Some(v);
                    }
                    self.tabs[ix].generation += 1;
                    self.apply_listing(ix, entries, false, false, cx);
                }
            }
            Msg::FsChanged(dirs) => {
                let now = Instant::now();
                for d in dirs {
                    self.pending_changes.entry(d).and_modify(|(_, last)| *last = now).or_insert((now, now));
                }
            }
            Msg::Notice(text, error) => self.notify_user(text, error),
            Msg::PropsStats { key, stats } => {
                if let Some(Modal::Properties(info)) = &mut self.modal {
                    if info.key == key {
                        info.stats = Some(stats);
                        self.announcement = format!(
                            "Size calculated: {} in {} files and {} folders.",
                            fs::format_size(stats.bytes),
                            stats.files,
                            stats.dirs
                        );
                    }
                }
            }
            Msg::DragOutDone => {
                let ix = self.active;
                self.reload_tab(ix, true, cx);
            }
        }
    }

    pub fn refresh_drives(&mut self) {
        let tx = self.tx.clone();
        self.last_drive_refresh = Instant::now();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Drives(win::drives()));
        });
    }

    // ---- loading ------------------------------------------------------------------------

    fn apply_listing(&mut self, ix: usize, mut entries: Vec<Arc<Entry>>, cancelled: bool, sorted: bool, cx: &mut Context<Self>) {
        if !sorted {
            let t = &self.tabs[ix];
            fs::sort(&mut entries, t.sort, t.ascending);
        }
        let is_active = ix == self.active;
        let t = &mut self.tabs[ix];
        t.loading = false;
        t.partial = cancelled;
        t.error = None;
        t.all = entries;
        t.refilter();
        Self::restore_view(t);
        if cancelled && is_active {
            let n = self.tabs[ix].entries.len();
            self.announce(format!("Loading stopped. Showing {n} items read so far."));
        }
        cx.notify();
    }

    /// Applies the selection/scroll saved before a (re)load, once, against the new entries.
    fn restore_view(t: &mut Tab) {
        if let Some(view) = t.pending_view.take() {
            let visible: HashSet<PathBuf> = t.entries.iter().map(|e| e.path.clone()).collect();
            t.selected = view.selected.into_iter().filter(|p| visible.contains(p)).collect();
            t.cursor = view.cursor.filter(|c| visible.contains(c));
            t.anchor = t.cursor.clone();
            match view.scroll {
                Some(offset) => t.scroll.0.borrow().base_handle.set_offset(offset),
                None => {
                    if let Some(c) = t.cursor_ix() {
                        t.scroll.scroll_to_item(c / t.cols.max(1), ScrollStrategy::Center);
                    }
                }
            }
        }
    }

    /// Re-reads a tab's location. `keep_view` keeps selection and scroll (refresh/live update).
    pub fn reload_tab(&mut self, ix: usize, keep_view: bool, cx: &mut Context<Self>) {
        let vis = self.prefs(cx).visibility();
        let sort_by = (self.tabs[ix].sort, self.tabs[ix].ascending);
        let drives = self.drives.clone();
        let drives_loaded = self.drives_loaded;
        let tx = self.tx.clone();
        let t = &mut self.tabs[ix];
        t.cancel.store(true, Ordering::Relaxed);
        t.cancel = Arc::new(AtomicBool::new(false));
        t.generation += 1;
        t.loading = true;
        t.loading_since = Instant::now();
        t.partial = false;
        t.loaded_count = 0;
        if matches!(t.location, Location::Search { .. }) {
            t.search = Some(SearchInfo::default());
        } else {
            t.search = None;
        }
        // Refreshes keep the old list until the new one is complete (no duplicates, no
        // flicker); fresh loads show entries as they arrive.
        t.progressive = !keep_view || t.all.is_empty();
        if keep_view {
            if t.pending_view.is_none() {
                t.pending_view = Some(t.capture_view());
            }
        } else {
            t.all.clear();
            t.entries.clear();
            t.selected.clear();
            t.cursor = None;
            t.anchor = None;
            t.error = None;
            if t.pending_view.as_ref().is_none_or(|v| v.scroll.is_none()) {
                t.scroll.0.borrow().base_handle.set_offset(Point::default());
            }
        }
        let (id, generation, cancel) = (t.id, t.generation, t.cancel.clone());
        match t.location.clone() {
            Location::Settings => self.apply_listing(ix, Vec::new(), false, true, cx),
            Location::ThisPc => {
                if drives_loaded {
                    self.apply_listing(ix, fs::drive_entries(&drives).into_iter().map(Arc::new).collect(), false, false, cx);
                }
                self.refresh_drives();
            }
            Location::Dir(dir) => {
                let tx = self.listing_tx.clone();
                std::thread::spawn(move || {
                    win::com_init_thread();
                    let result = fs::stream_dir(&dir, vis, sort_by, &cancel, |entries| {
                        let _ = tx.try_send(Msg::Batch { tab: id, generation, entries, dir: None, skipped: 0 });
                    })
                    .map_err(|e| describe_open_error(&dir, &e));
                    let _ = tx.try_send(Msg::Listed { tab: id, generation, result });
                });
            }
            Location::Server(server) => {
                std::thread::spawn(move || {
                    let result = win::net_shares(&server).map(|s| (fs::share_entries(&server, &s), false));
                    let _ = tx.send(Msg::Listed { tab: id, generation, result });
                });
            }
            Location::Search { root, query } => {
                let tx2 = tx.clone();
                std::thread::spawn(move || {
                    win::com_init_thread();
                    let outcome = fs::search(&root, &query, vis, sort_by, &cancel, |entries, dir, skipped| {
                        let _ = tx2.send(Msg::Batch { tab: id, generation, entries, dir: Some(dir.to_path_buf()), skipped });
                    });
                    let _ = tx.send(Msg::Searched { tab: id, generation, outcome });
                });
            }
            Location::RecycleBin => {
                std::thread::spawn(move || {
                    win::com_init_thread();
                    let _ = tx.send(Msg::Recycled { tab: id, generation, items: shell::recycle_bin_items() });
                });
            }
        }
        cx.notify();
    }

    /// Stops a slow scan or search, keeping what was found.
    /// Stops a slow scan or search right away: the request is retired immediately (late
    /// results are discarded) and whatever was already shown stays.
    pub fn stop_loading(&mut self, cx: &mut Context<Self>) {
        let t = self.tab_mut();
        let (sort, asc) = (t.sort, t.ascending);
        if !t.loading {
            return;
        }
        t.cancel.store(true, Ordering::Relaxed);
        t.generation += 1;
        t.loading = false;
        t.partial = true;
        if t.progressive {
            fs::sort(&mut t.all, sort, asc);
            t.refilter();
        }
        Self::restore_view(t);
        let n = t.entries.len();
        if let Some(info) = t.search.as_mut() {
            info.state = SearchState::Stopped;
            info.current = None;
        }
        self.announce(format!("Stopped. Showing {n} items found so far."));
        cx.notify();
    }

    fn sync_watches(&mut self) {
        let Some(watcher) = self.watcher.as_mut() else { return };
        // Only folders that listed successfully: watching a dead network path would block.
        let wanted: HashSet<PathBuf> =
            self.tabs.iter().filter(|t| t.watchable && t.error.is_none()).filter_map(|t| t.location.dir().map(Path::to_path_buf)).collect();
        for gone in self.watched.difference(&wanted).cloned().collect::<Vec<_>>() {
            let _ = watcher.unwatch(&gone);
            self.watched.remove(&gone);
        }
        for new in wanted.difference(&self.watched).cloned().collect::<Vec<_>>() {
            if watcher.watch(&new, notify::RecursiveMode::NonRecursive).is_ok() {
                self.watched.insert(new);
            }
        }
    }

    fn on_prefs_changed(&mut self, cx: &mut Context<Self>) {
        let now = self.prefs(cx).visibility();
        if now != self.applied {
            self.applied = now;
            // Visibility applies to every tab, not just the active one.
            for ix in 0..self.tabs.len() {
                self.reload_tab(ix, true, cx);
            }
        }
        cx.notify();
    }

    /// Takes a location's remembered view / sort (or the defaults) into tab `ix`.
    fn apply_folder_view(&mut self, ix: usize, cx: &App) {
        let v = cx.global::<Prefs>().view_for(&self.tabs[ix].location);
        let t = &mut self.tabs[ix];
        t.mode = v.view;
        t.sort = v.sort;
        t.ascending = v.ascending;
        if matches!(t.location, Location::RecycleBin) && !cx.global::<Prefs>().folder_views.contains_key("::recyclebin") {
            t.sort = SortKey::Modified;
            t.ascending = false;
        }
    }

    // ---- navigation -------------------------------------------------------------------------

    fn open_tab(&mut self, location: Location, select: Option<PathBuf>, cx: &mut Context<Self>) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut tab = Tab::new(id, location);
        if let Some(p) = select {
            tab.pending_view = Some(ViewState { selected: vec![p.clone()], cursor: Some(p), scroll: None });
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.apply_folder_view(self.active, cx);
        self.reload_tab(self.active, false, cx);
    }

    pub fn navigate(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate_with(location, None, window, cx);
    }

    pub fn navigate_with(&mut self, location: Location, select: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        self.renaming = None;
        if self.tab().location == location && select.is_none() {
            return;
        }
        if self.tab().location != location {
            let tab = self.tab_mut();
            let entry = tab.history_entry();
            tab.location = location.clone();
            tab.back.push(entry);
            if tab.back.len() > 100 {
                tab.back.remove(0);
            }
            tab.forward.clear();
            tab.set_filter(String::new());
            tab.watchable = false;
            self.set_filter_text("", window, cx);
            let ix = self.active;
            self.apply_folder_view(ix, cx);
        }
        self.tab_mut().pending_view =
            select.map(|p| ViewState { selected: vec![p.clone()], cursor: Some(p), scroll: None });
        self.editing_path = false;
        self.after_location_change(cx);
    }

    fn after_location_change(&mut self, cx: &mut Context<Self>) {
        let ix = self.active;
        self.marquee = None;
        self.reload_tab(ix, false, cx);
        self.sync_watches();
        self.reveal_in_tree(cx);
        if let Location::Dir(p) = &self.tab().location {
            let p = p.clone();
            if self.prefs(cx).last_location.as_ref() != Some(&p) {
                cx.update_global::<Prefs, _>(|prefs, _| prefs.last_location = Some(p));
                cx.global::<Prefs>().save();
            }
        }
        if self.notice.as_ref().is_some_and(|n| n.error) {
            self.notice = None;
        }
        let title = self.tab().location.title();
        self.announce(format!("Opened {title}"));
        self.save_session(cx);
        cx.notify();
    }

    /// Goes `steps` entries back (or forward) in the tab's history.
    pub fn jump_history(&mut self, back: bool, steps: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        let tab = self.tab_mut();
        let available = if back { tab.back.len() } else { tab.forward.len() };
        if steps == 0 || steps > available {
            return;
        }
        let mut current = tab.history_entry();
        let mut entry = None;
        for _ in 0..steps {
            let next = if back { tab.back.pop() } else { tab.forward.pop() }.unwrap();
            if back { tab.forward.push(current) } else { tab.back.push(current) }
            current = next.clone();
            entry = Some(next);
        }
        let entry = entry.unwrap();
        tab.location = entry.location;
        tab.set_filter(String::new());
        tab.watchable = false;
        self.set_filter_text("", window, cx);
        self.renaming = None;
        let ix = self.active;
        self.apply_folder_view(ix, cx);
        match entry.cache {
            // A search comes back with its results, selection and scroll, without re-running.
            Some(cache) => {
                let t = &mut self.tabs[ix];
                t.cancel.store(true, Ordering::Relaxed);
                t.generation += 1;
                t.loading = false;
                t.error = None;
                t.all = cache.all;
                t.search = Some(cache.info);
                t.partial = t.search.as_ref().is_some_and(|i| i.state == SearchState::Stopped);
                t.refilter();
                t.pending_view = Some(entry.view);
                Self::restore_view(t);
                let title = t.location.title();
                self.announce(format!("Back to {title}"));
                self.save_session(cx);
                cx.notify();
            }
            None => {
                self.tabs[ix].pending_view = Some(entry.view);
                self.after_location_change(cx);
            }
        }
    }

    fn go_history(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.jump_history(back, 1, window, cx);
    }

    pub fn go_back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        self.go_history(true, window, cx);
    }

    pub fn go_forward(&mut self, _: &Forward, window: &mut Window, cx: &mut Context<Self>) {
        self.go_history(false, window, cx);
    }

    pub fn go_up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.tab().location.clone();
        if let Some(parent) = current.parent() {
            // Select the folder we came from, like Explorer.
            let select = match &current {
                Location::Dir(p) => Some(p.clone()),
                _ => None,
            };
            self.navigate_with(parent, select, window, cx);
        }
    }

    pub fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        let ix = self.active;
        // Folder contents and transient read errors can change without new entry metadata.
        if matches!(self.preview.as_ref().map(|p| &p.content), Some(PreviewContent::Folder { .. } | PreviewContent::Message(_))) {
            self.preview = None;
        }
        self.refresh_drives();
        self.reload_tab(ix, true, cx);
        self.announce("Refreshed");
    }

    pub fn toggle_hidden(&mut self, _: &ToggleHidden, _: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.show_hidden = !p.show_hidden);
        let on = self.prefs(cx).show_hidden;
        self.announce(if on { "Showing hidden items" } else { "Hiding hidden items" });
    }

    pub fn toggle_protected(&mut self, _: &ToggleProtected, _: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| {
            p.show_protected = !p.show_protected;
            if p.show_protected {
                p.show_hidden = true;
            }
        });
        let on = self.prefs(cx).show_protected;
        self.announce(if on { "Showing protected operating system files" } else { "Hiding protected operating system files" });
    }

    /// Sorts this tab (toggling direction when the key is already active) and remembers it
    /// for this folder.
    pub fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        let t = self.tab();
        let ascending = if t.sort == key { !t.ascending } else { true };
        self.set_sort_dir(key, ascending, cx);
    }

    pub fn set_sort_dir(&mut self, key: SortKey, ascending: bool, cx: &mut Context<Self>) {
        let loc = self.tab().location.clone();
        let mode = self.tab().mode;
        self.update_prefs(cx, |p| p.remember_view(&loc, mode, key, ascending));
        // Tabs showing the same folder follow; unrelated tabs keep their own.
        for t in self.tabs.iter_mut().filter(|t| t.location == loc) {
            t.sort = key;
            t.ascending = ascending;
            let mut all = std::mem::take(&mut t.all);
            fs::sort(&mut all, key, ascending);
            t.all = all;
            t.refilter();
        }
        let name = match key {
            SortKey::Name => "name",
            SortKey::Modified => if matches!(loc, Location::RecycleBin) { "date deleted" } else { "date modified" },
            SortKey::Kind => "type",
            SortKey::Size => "size",
            SortKey::Folder => if matches!(loc, Location::RecycleBin) { "original location" } else { "folder" },
        };
        self.announce(format!("Sorted by {name}, {}", if ascending { "ascending" } else { "descending" }));
    }

    /// Switches this tab's view, keeping the focused / first visible item in place.
    pub fn set_view(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        let width = f32::from(self.list_bounds.get().size.width).max(300.);
        let t = self.tab();
        if t.mode == mode {
            return;
        }
        let old = Grid::new(t.mode, width);
        let offset = t.scroll_offset();
        let top_ix = old.item_at(point(px(PAD_X + 1.), -offset.y + px(PAD_Y + 1.)), t.entries.len());
        // Anchor: the cursor if it's on screen, else the first visible item.
        let view_h = f32::from(self.list_bounds.get().size.height);
        let cursor_visible = t.cursor_ix().filter(|&c| {
            let y = f32::from(old.cell(c).origin.y + offset.y);
            y >= 0. && y < view_h
        });
        let anchor = cursor_visible.or(top_ix);
        let anchor_y = anchor.map(|a| f32::from(old.cell(a).origin.y + offset.y)).unwrap_or(0.);
        let loc = t.location.clone();
        let (sort, asc) = (t.sort, t.ascending);
        self.update_prefs(cx, |p| p.remember_view(&loc, mode, sort, asc));
        let new = Grid::new(mode, width);
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if t.location != loc {
                continue;
            }
            t.mode = mode;
            if i == self.active {
                let y = anchor.map(|a| f32::from(new.cell(a).origin.y) - anchor_y.max(0.)).unwrap_or(0.).max(0.);
                t.scroll.0.borrow().base_handle.set_offset(point(px(0.), px(-y)));
            }
        }
        self.announce(format!("View: {}", mode.label()));
        cx.notify();
    }

    /// The pane geometry for the active tab.
    pub fn grid(&self) -> Grid {
        Grid::new(self.tab().mode, f32::from(self.list_bounds.get().size.width).max(300.))
    }

    pub fn view_step(&mut self, up: bool, cx: &mut Context<Self>) {
        let next = self.tab().mode.step(up);
        self.set_view(next, cx);
    }

    /// Ctrl+wheel over the file pane: one view step per wheel notch; touchpads accumulate.
    pub fn ctrl_wheel(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        let step = match delta {
            ScrollDelta::Lines(p) => {
                self.wheel_accum = 0.;
                if p.y > 0. { 1 } else if p.y < 0. { -1 } else { 0 }
            }
            ScrollDelta::Pixels(p) => {
                self.wheel_accum += f32::from(p.y);
                if self.wheel_accum.abs() >= 60. {
                    let s = self.wheel_accum.signum() as i32;
                    self.wheel_accum = 0.;
                    s
                } else {
                    0
                }
            }
        };
        if step != 0 {
            self.view_step(step > 0, cx);
        }
    }

    pub fn new_window(&mut self, _: &NewWindow, _: &mut Window, cx: &mut Context<Self>) {
        let loc = self.tab().location.clone();
        crate::open_window(loc, None, cx);
    }

    // ---- tabs -----------------------------------------------------------------------------

    /// Ctrl+T / +: opens the configured new-tab location.
    pub fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        let home = || dirs::home_dir().map(Location::Dir).unwrap_or(Location::ThisPc);
        let location = match &self.prefs(cx).new_tab {
            NewTabTarget::CurrentFolder => match &self.tab().location {
                Location::Search { root, .. } => Location::Dir(root.clone()),
                Location::Settings => home(),
                other => other.clone(),
            },
            NewTabTarget::Home => home(),
            NewTabTarget::ThisPc => Location::ThisPc,
            NewTabTarget::Folder(p) => Location::Dir(p.clone()),
        };
        self.open_tab_at(location, window, cx);
    }

    /// Opens a folder in a new tab without switching to it (middle-click).
    pub fn open_tab_background(&mut self, location: Location, cx: &mut Context<Self>) {
        let active = self.active;
        let title = location.title();
        self.open_tab(location, None, cx);
        self.active = active;
        self.announce(format!("Opened {title} in a background tab"));
        cx.notify();
    }

    /// Copies a tab: location, history, filter, selection and scroll.
    pub fn duplicate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.tabs.get(ix) else { return };
        let closed = self.snapshot_tab(src);
        self.restore_closed(closed, ix + 1, window, cx);
        self.announce("Duplicated tab");
    }

    fn snapshot_tab(&self, t: &Tab) -> ClosedTab {
        let entry = t.history_entry();
        ClosedTab { location: t.location.clone(), back: t.back.clone(), forward: t.forward.clone(), filter: t.filter.clone(), view: entry.view, cache: entry.cache }
    }

    /// Opens a tab from a snapshot at position `at`, with its history, filter, selection and
    /// scroll (and cached search results).
    fn restore_closed(&mut self, c: ClosedTab, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut tab = Tab::new(id, c.location);
        tab.back = c.back;
        tab.forward = c.forward;
        let at = at.min(self.tabs.len());
        self.tabs.insert(at, tab);
        self.active = at;
        self.apply_folder_view(at, cx);
        let t = &mut self.tabs[at];
        t.set_filter(c.filter.clone());
        match c.cache {
            Some(cache) => {
                t.all = cache.all;
                t.search = Some(cache.info);
                t.refilter();
                t.pending_view = Some(c.view);
                Self::restore_view(t);
            }
            None => {
                t.pending_view = Some(c.view);
                self.reload_tab(at, true, cx);
            }
        }
        self.renaming = None;
        self.editing_path = false;
        self.set_filter_text(&c.filter, window, cx);
        self.tab_scroll.scroll_to_item(at);
        window.focus(&self.list_focus, cx);
        self.save_session(cx);
        cx.notify();
    }

    /// Moves tab `from` to position `to` (drag to reorder).
    pub fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let active_id = self.tab().id;
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        self.active = self.tabs.iter().position(|t| t.id == active_id).unwrap_or(0);
        self.announce(format!("Moved tab to position {}", to + 1));
        self.save_session(cx);
        cx.notify();
    }

    /// Closes every tab except `keep` (or those after it with `right_only`).
    pub fn close_other_tabs(&mut self, keep: usize, right_only: bool, window: &mut Window, cx: &mut Context<Self>) {
        let keep_id = match self.tabs.get(keep) {
            Some(t) => t.id,
            None => return,
        };
        let victims: Vec<u64> =
            self.tabs.iter().enumerate().filter(|(i, _)| if right_only { *i > keep } else { *i != keep }).map(|(_, t)| t.id).collect();
        for id in victims {
            if let Some(ix) = self.tabs.iter().position(|t| t.id == id) {
                self.close_tab_at(ix, window, cx);
            }
        }
        if let Some(ix) = self.tabs.iter().position(|t| t.id == keep_id) {
            self.activate_tab(ix, window, cx);
        }
    }

    pub fn activate_tab_number(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        let ix = if n == usize::MAX { self.tabs.len() - 1 } else { n.min(self.tabs.len() - 1) };
        self.activate_tab(ix, window, cx);
    }

    pub fn tab1(&mut self, _: &ActivateTab1, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(0, w, cx);
    }
    pub fn tab2(&mut self, _: &ActivateTab2, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(1, w, cx);
    }
    pub fn tab3(&mut self, _: &ActivateTab3, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(2, w, cx);
    }
    pub fn tab4(&mut self, _: &ActivateTab4, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(3, w, cx);
    }
    pub fn tab5(&mut self, _: &ActivateTab5, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(4, w, cx);
    }
    pub fn tab6(&mut self, _: &ActivateTab6, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(5, w, cx);
    }
    pub fn tab7(&mut self, _: &ActivateTab7, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(6, w, cx);
    }
    pub fn tab8(&mut self, _: &ActivateTab8, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(7, w, cx);
    }
    pub fn tab_last(&mut self, _: &ActivateLastTab, w: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_number(usize::MAX, w, cx);
    }
    pub fn view_larger(&mut self, _: &ViewLarger, _: &mut Window, cx: &mut Context<Self>) {
        self.view_step(true, cx);
    }
    pub fn view_smaller(&mut self, _: &ViewSmaller, _: &mut Window, cx: &mut Context<Self>) {
        self.view_step(false, cx);
    }
    pub fn view_details(&mut self, _: &ViewDetails, _: &mut Window, cx: &mut Context<Self>) {
        self.set_view(ViewMode::Details, cx);
    }
    pub fn view_list(&mut self, _: &ViewList, _: &mut Window, cx: &mut Context<Self>) {
        self.set_view(ViewMode::List, cx);
    }
    pub fn view_small(&mut self, _: &ViewSmallIcons, _: &mut Window, cx: &mut Context<Self>) {
        self.set_view(ViewMode::SmallIcons, cx);
    }
    pub fn view_medium(&mut self, _: &ViewMediumIcons, _: &mut Window, cx: &mut Context<Self>) {
        self.set_view(ViewMode::MediumIcons, cx);
    }
    pub fn view_large(&mut self, _: &ViewLargeIcons, _: &mut Window, cx: &mut Context<Self>) {
        self.set_view(ViewMode::LargeIcons, cx);
    }

    pub fn duplicate_tab_action(&mut self, _: &DuplicateTab, window: &mut Window, cx: &mut Context<Self>) {
        self.duplicate_tab(self.active, window, cx);
    }

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|tab| tab.location == Location::Settings) {
            self.activate_tab(ix, window, cx);
            window.focus(&self.list_focus, cx);
        } else {
            self.open_tab_at(Location::Settings, window, cx);
        }
    }

    pub fn open_tab_at(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        self.editing_path = false;
        self.marquee = None;
        self.open_tab(location, None, cx);
        self.save_session(cx);
        self.set_filter_text("", window, cx);
        self.tab_scroll.scroll_to_item(self.active);
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    pub fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.request_close(window, cx);
            return;
        }
        let snapshot = self.snapshot_tab(&self.tabs[ix]);
        let tab = self.tabs.remove(ix);
        self.closed_tabs.push(snapshot);
        if self.closed_tabs.len() > 20 {
            self.closed_tabs.remove(0);
        }
        tab.cancel.store(true, Ordering::Relaxed);
        if self.active > ix || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.renaming = None;
        self.editing_path = false;
        self.sync_watches();
        let filter = self.tab().filter.clone();
        self.set_filter_text(&filter, window, cx);
        let title = self.tab().location.title();
        self.announce(format!("Closed tab. {title} is active. Ctrl+Shift+T reopens it."));
        self.save_session(cx);
        cx.notify();
    }

    pub fn reopen_closed_tab(&mut self, _: &ReopenClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.closed_tabs.pop() {
            Some(c) => {
                let at = self.tabs.len();
                let title = c.location.title();
                self.restore_closed(c, at, window, cx);
                self.announce(format!("Reopened {title}"));
            }
            None => self.announce("No recently closed tabs"),
        }
    }

    pub fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_at(self.active, window, cx);
    }

    pub fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() && ix != self.active {
            self.active = ix;
            self.renaming = None;
            self.editing_path = false;
            let filter = self.tab().filter.clone();
            self.set_filter_text(&filter, window, cx);
            self.tab_scroll.scroll_to_item(ix);
            self.marquee = None;
            let text = format!("Tab {} of {}: {}", ix + 1, self.tabs.len(), self.tab().location.title());
            self.announce(text);
            self.save_session(cx);
            cx.notify();
        }
    }

    pub fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab((self.active + 1) % self.tabs.len(), window, cx);
    }

    pub fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.tabs.len();
        self.activate_tab((self.active + n - 1) % n, window, cx);
    }

    // ---- selection ----------------------------------------------------------------------------

    pub fn selected_entries(&self) -> Vec<Arc<Entry>> {
        let t = self.tab();
        t.entries.iter().filter(|e| t.selected.contains(&e.path)).cloned().collect()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_entries().into_iter().map(|e| e.path.clone()).collect()
    }

    fn select_range(&mut self, from: usize, to: usize, add: bool) {
        let t = self.tab_mut();
        if t.entries.is_empty() {
            return;
        }
        if !add {
            t.selected.clear();
        }
        let last = t.entries.len() - 1;
        let (a, b) = if from <= to { (from, to) } else { (to, from) };
        for e in &t.entries[a.min(last)..=b.min(last)] {
            t.selected.insert(e.path.clone());
        }
    }

    fn click_suppressed(&mut self) -> bool {
        if self.marquee.as_ref().is_some_and(|m| m.active) {
            // The click that ends a box selection.
            self.marquee = None;
            self.announce_selection();
            return true;
        }
        self.suppress_click_until.take().is_some_and(|t| Instant::now() < t)
    }

    pub fn click_row(&mut self, ix: usize, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        if self.click_suppressed() {
            return;
        }
        if self.renaming.is_some() {
            self.commit_rename(window, cx);
        }
        let m = ev.modifiers();
        let Some(path) = self.tab().entries.get(ix).map(|e| e.path.clone()) else { return };
        if m.shift {
            let anchor = self.tab().anchor.as_deref().and_then(|a| self.tab().index_of(a)).unwrap_or(ix);
            self.select_range(anchor, ix, m.control);
        } else if m.control {
            let t = self.tab_mut();
            if !t.selected.remove(&path) {
                t.selected.insert(path.clone());
            }
            t.anchor = Some(path.clone());
        } else {
            let t = self.tab_mut();
            t.selected.clear();
            t.selected.insert(path.clone());
            t.anchor = Some(path.clone());
        }
        self.tab_mut().cursor = Some(path);
        if ev.click_count() >= 2 && !m.control && !m.shift {
            let entry = self.tab().entries[ix].clone();
            self.open_entries(vec![entry], window, cx);
        }
        self.announce_selection();
        cx.notify();
    }

    /// Item check box: toggles just this item, keeping the rest of the selection.
    pub fn toggle_item(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        let Some(path) = self.tab().entries.get(ix).map(|e| e.path.clone()) else { return };
        let t = self.tab_mut();
        if !t.selected.remove(&path) {
            t.selected.insert(path.clone());
        }
        t.anchor = Some(path.clone());
        t.cursor = Some(path);
        self.announce_selection();
        cx.notify();
    }

    /// Header check box: select all / none.
    pub fn toggle_all(&mut self, cx: &mut Context<Self>) {
        let t = self.tab_mut();
        if !t.entries.is_empty() && t.selected.len() == t.entries.len() {
            t.selected.clear();
        } else {
            t.selected = t.entries.iter().map(|e| e.path.clone()).collect();
        }
        self.announce_selection();
        cx.notify();
    }

    /// Window position -> position in the (unscrolled) pane content.
    pub fn to_content(&self, position: Point<Pixels>) -> Point<Pixels> {
        let b = self.list_bounds.get();
        point(position.x - b.origin.x, position.y - b.origin.y - self.tab().scroll_offset().y)
    }

    /// The item under a window position, if any (whole row / cell).
    pub fn item_at(&self, position: Point<Pixels>) -> Option<usize> {
        if !self.list_bounds.get().contains(&position) {
            return None;
        }
        self.grid().item_at(self.to_content(position), self.tab().entries.len())
    }

    /// Whether a press here may start box selection: empty space, or the non-name columns
    /// of a Details row / the margin of an icon cell.
    pub fn marquee_allowed(&self, position: Point<Pixels>) -> bool {
        let Some(ix) = self.item_at(position) else { return true };
        let g = self.grid();
        let c = self.to_content(position);
        let cell = g.cell(ix);
        if g.is_grid() {
            let inset = px(6.);
            return c.x < cell.left() + inset || c.x > cell.right() - inset || c.y < cell.top() + px(3.) || c.y > cell.bottom() - px(3.);
        }
        // Past the end of the name text (estimated), or past the Name column.
        let show_ext = true;
        let chars = self.tab().entries[ix].display_name(show_ext).chars().count() as f32;
        let text_end = self.name_start.get() + 24. + chars * 7.2 + 10.;
        c.x > px(text_end.min(self.name_end.get()))
    }

    /// The ⌄ after a breadcrumb: that folder's subfolders.
    pub fn crumb_children_menu(&mut self, of: Location, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        match of {
            Location::Dir(d) => {
                self.announce("Loading folders…");
                self.list_children(d, Some(pos), cx);
            }
            Location::ThisPc => {
                let items = self
                    .drives
                    .iter()
                    .map(|d| {
                        let root = d.root.clone();
                        item(d.display_name(), move |this: &mut Explorer, w, cx| this.navigate(Location::Dir(root.clone()), w, cx)).enabled(d.connected)
                    })
                    .collect();
                self.open_menu("Drives", pos, items, window, cx);
            }
            _ => {}
        }
    }

    /// Folders a search couldn't read, as a results list.
    pub fn show_skipped(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(info) = self.tab().search.clone() else { return };
        let mut results: Vec<ops::ItemResult> = info
            .skipped
            .iter()
            .map(|(p, why)| ops::ItemResult { source: p.clone(), target: None, outcome: Outcome::Skipped(why.clone()) })
            .collect();
        if info.skipped_count > results.len() {
            let more = info.skipped_count - results.len();
            results.push(ops::ItemResult { source: PathBuf::from(format!("… and {more} more")), target: None, outcome: Outcome::Skipped(String::new()) });
        }
        let title = format!("{} folder(s) couldn't be searched, so results may be incomplete.", info.skipped_count);
        self.open_modal(Modal::Results { title, results }, window, cx);
    }

    /// Right-click on a sidebar item.
    pub fn sidebar_menu(&self, loc: &Location, kind: SidebarKind, cx: &App) -> Vec<MenuItem> {
        if kind == SidebarKind::Pin {
            if let Location::Dir(p) = loc {
                return self.pin_menu(p.clone(), cx);
            }
        }
        let (a, b) = (loc.clone(), loc.clone());
        let mut items = vec![
            item("Open", move |this: &mut Explorer, w, cx| this.navigate(a.clone(), w, cx)),
            item("Open in new tab", move |this: &mut Explorer, w, cx| this.open_tab_at(b.clone(), w, cx)).key("Middle-click"),
        ];
        match loc {
            Location::Dir(p) => {
                let (c, d, e) = (p.clone(), p.clone(), p.clone());
                let pinned = cx.global::<Prefs>().is_pinned(p);
                items.push(item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(c.clone()), None, cx)));
                items.push(MenuItem::Separator);
                items.push(item(if pinned { "Unpin from sidebar" } else { "Pin to sidebar" }, move |this: &mut Explorer, _, cx| this.toggle_pin(d.clone(), cx)));
                items.push(item("Properties", move |this: &mut Explorer, w, cx| this.show_properties(vec![e.clone()], w, cx)));
            }
            Location::RecycleBin => {
                items.push(MenuItem::Separator);
                items.push(item("Open in Windows Recycle Bin", |_: &mut Explorer, _, _| win::open_recycle_bin()));
            }
            _ => {}
        }
        items
    }

    /// `additive` (Ctrl / Shift): keep the current selection and add to it.
    pub fn begin_marquee(&mut self, position: Point<Pixels>, additive: bool) {
        let start = self.to_content(position);
        let base = if additive { self.tab().selected.clone() } else { HashSet::new() };
        self.marquee = Some(Marquee { start, current: start, base, active: false });
    }

    pub fn update_marquee(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.marquee.is_none() {
            return;
        }
        // Scroll when dragging past the top / bottom edge.
        let b = self.list_bounds.get();
        let edge = px(24.);
        let dy = if position.y > b.bottom() - edge {
            -16.
        } else if position.y < b.top() + edge {
            16.
        } else {
            0.
        };
        if dy != 0. && self.marquee.as_ref().is_some_and(|m| m.active) {
            let t = self.tab();
            let rows = self.grid().rows(t.entries.len()) as f32;
            let max = (rows * self.grid().cell_h + 2. * PAD_Y - f32::from(b.size.height)).max(0.);
            let off = t.scroll_offset();
            let y = (f32::from(off.y) + dy).clamp(-max, 0.);
            t.scroll.0.borrow().base_handle.set_offset(point(off.x, px(y)));
        }
        let current = self.to_content(position);
        let grid = self.grid();
        let n = self.tab().entries.len();
        let Some(m) = self.marquee.as_mut() else { return };
        m.current = current;
        if !m.active {
            let d = (m.current - m.start).map(|v| v.abs());
            if d.x < px(4.) && d.y < px(4.) {
                return;
            }
            m.active = true;
        }
        let rect = m.rect();
        let mut selected = m.base.clone();
        let t = &self.tabs[self.active];
        let hits: Vec<PathBuf> = grid.items_in(rect, n).into_iter().map(|i| t.entries[i].path.clone()).collect();
        let last = hits.last().cloned();
        selected.extend(hits);
        let t = &mut self.tabs[self.active];
        t.selected = selected;
        if let Some(p) = last {
            t.cursor = Some(p.clone());
            t.anchor = Some(p);
        }
        cx.notify();
    }

    pub fn end_marquee(&mut self, cx: &mut Context<Self>) {
        if let Some(m) = self.marquee.take() {
            if m.active {
                // The mouse-up that ends a box selection isn't also a click.
                self.suppress_click_until = Some(Instant::now() + Duration::from_millis(300));
                self.announce_selection();
            }
            cx.notify();
        }
    }

    /// Right-click in the list: the item menu over an item, the folder menu elsewhere.
    pub fn context_click(&mut self, position: Point<Pixels>, ctrl: bool, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.item_at(position) {
            Some(ix) => {
                self.context_click_row(ix, position, shift, window, cx);
            }
            None => {
                if !ctrl {
                    self.tab_mut().selected.clear();
                }
                if shift {
                    self.shell_menu_at(position, true, window, cx);
                    return;
                }
                let items = self.background_menu(cx);
                self.open_menu("Folder", position, items, window, cx);
            }
        }
    }

    /// Right-click on an item: keep a multi-selection that includes it, else select just it.
    /// Shift+right-click opens Windows' full menu directly.
    pub fn context_click_row(&mut self, ix: usize, position: Point<Pixels>, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.tab().entries.get(ix).map(|e| e.path.clone()) else { return };
        if !self.tab().selected.contains(&path) {
            let t = self.tab_mut();
            t.selected.clear();
            t.selected.insert(path.clone());
            t.anchor = Some(path.clone());
        }
        self.tab_mut().cursor = Some(path);
        if shift {
            self.shell_menu_at(position, true, window, cx);
            return;
        }
        let items = self.item_menu(cx);
        self.open_menu("Item", position, items, window, cx);
    }

    pub fn click_background(&mut self, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(ev, ClickEvent::Keyboard(_)) {
            return;
        }
        window.focus(&self.list_focus, cx);
        if self.click_suppressed() {
            return;
        }
        if self.renaming.is_some() {
            self.commit_rename(window, cx);
        }
        if !ev.modifiers().control {
            self.tab_mut().selected.clear();
            self.announce_selection();
        }
        cx.notify();
    }

    fn announce_selection(&mut self) {
        let n = self.tab().selected.len();
        let text = match n {
            0 => "No items selected".to_string(),
            1 => {
                let e = self.selected_entries().into_iter().next();
                e.map(|e| format!("{}, {}, selected", e.name, e.kind)).unwrap_or_default()
            }
            n => format!("{n} items selected"),
        };
        self.announce(text);
    }

    /// Status bar text for the selection: counts, and file bytes with clear wording when
    /// folders are involved (their contents aren't measured here).
    pub fn selection_summary(&self) -> Option<String> {
        let sel = self.selected_entries();
        if sel.is_empty() {
            return None;
        }
        let files: Vec<&Arc<Entry>> = sel.iter().filter(|e| !e.is_dir).collect();
        let folders = sel.len() - files.len();
        let bytes: u64 = files.iter().map(|e| e.size).sum();
        let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        Some(match (files.len(), folders) {
            (1, 0) => format!("1 file selected, {}", fs::format_size(bytes)),
            (f, 0) => format!("{f} files selected, {} total", fs::format_size(bytes)),
            (0, d) => format!("{} selected (open Properties for size)", plural(d, "folder", "folders")),
            (f, d) => format!(
                "{} and {} selected · {} in files (folder contents not counted)",
                plural(f, "file", "files"),
                plural(d, "folder", "folders"),
                fs::format_size(bytes)
            ),
        })
    }

    fn move_cursor(&mut self, to: isize, mode: CursorMove, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let len = self.tab().entries.len();
        if len == 0 {
            return;
        }
        let next = to.clamp(0, len as isize - 1) as usize;
        let path = self.tab().entries[next].path.clone();
        match mode {
            CursorMove::Extend => {
                let anchor = self.tab().anchor.as_deref().and_then(|a| self.tab().index_of(a));
                let anchor = match anchor {
                    Some(a) => a,
                    None => {
                        let a = self.tab().cursor_ix().unwrap_or(next);
                        let ap = self.tab().entries[a].path.clone();
                        self.tab_mut().anchor = Some(ap);
                        a
                    }
                };
                self.select_range(anchor, next, false);
            }
            CursorMove::Select => {
                let t = self.tab_mut();
                t.selected.clear();
                t.selected.insert(path.clone());
                t.anchor = Some(path.clone());
            }
            // Ctrl+arrows: move the focus only; Ctrl+Space toggles.
            CursorMove::Only => {}
        }
        let row = next / self.grid().cols;
        let t = self.tab_mut();
        t.cursor = Some(path.clone());
        t.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        if mode == CursorMove::Only {
            let e = self.tab().entries[next].clone();
            let state = if self.tab().selected.contains(&path) { "selected" } else { "not selected" };
            self.announce(format!("{}, {state}. Ctrl+Space toggles.", e.name));
        } else {
            self.announce_selection();
        }
        cx.notify();
    }

    fn cursor_or(&self, fallback: isize) -> isize {
        self.tab().cursor_ix().map(|i| i as isize).unwrap_or(fallback)
    }

    fn page_items(&self) -> isize {
        let g = self.grid();
        let h = f32::from(self.list_bounds.get().size.height);
        (((h / g.cell_h) as isize - 1).max(1)) * g.cols as isize
    }

    fn step_cursor(&mut self, dir: Step, mode: CursorMove, cx: &mut Context<Self>) {
        let cols = self.grid().cols as isize;
        let grid = self.grid().is_grid();
        let target = match dir {
            Step::Down => self.cursor_or(-cols) + cols,
            Step::Up => self.cursor_or(cols) - cols,
            Step::Left if grid => self.cursor_or(1) - 1,
            Step::Right if grid => self.cursor_or(-1) + 1,
            Step::Left | Step::Right => return,
            Step::First => 0,
            Step::Last => isize::MAX / 2,
            Step::PageDown => self.cursor_or(0) + self.page_items(),
            Step::PageUp => self.cursor_or(0) - self.page_items(),
        };
        self.move_cursor(target, mode, cx);
    }

    pub fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Down, CursorMove::Select, cx);
    }
    pub fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Up, CursorMove::Select, cx);
    }
    pub fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Left, CursorMove::Select, cx);
    }
    pub fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Right, CursorMove::Select, cx);
    }
    pub fn extend_next(&mut self, _: &ExtendNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Down, CursorMove::Extend, cx);
    }
    pub fn extend_prev(&mut self, _: &ExtendPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Up, CursorMove::Extend, cx);
    }
    pub fn extend_left(&mut self, _: &ExtendLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Left, CursorMove::Extend, cx);
    }
    pub fn extend_right(&mut self, _: &ExtendRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Right, CursorMove::Extend, cx);
    }
    pub fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::First, CursorMove::Select, cx);
    }
    pub fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Last, CursorMove::Select, cx);
    }
    pub fn extend_first(&mut self, _: &ExtendFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::First, CursorMove::Extend, cx);
    }
    pub fn extend_last(&mut self, _: &ExtendLast, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Last, CursorMove::Extend, cx);
    }
    pub fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageDown, CursorMove::Select, cx);
    }
    pub fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageUp, CursorMove::Select, cx);
    }
    pub fn extend_page_down(&mut self, _: &ExtendPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageDown, CursorMove::Extend, cx);
    }
    pub fn extend_page_up(&mut self, _: &ExtendPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageUp, CursorMove::Extend, cx);
    }
    pub fn cursor_next(&mut self, _: &CursorNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Down, CursorMove::Only, cx);
    }
    pub fn cursor_prev(&mut self, _: &CursorPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Up, CursorMove::Only, cx);
    }
    pub fn cursor_left(&mut self, _: &CursorLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Left, CursorMove::Only, cx);
    }
    pub fn cursor_right(&mut self, _: &CursorRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Right, CursorMove::Only, cx);
    }
    pub fn cursor_first(&mut self, _: &CursorFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::First, CursorMove::Only, cx);
    }
    pub fn cursor_last(&mut self, _: &CursorLast, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::Last, CursorMove::Only, cx);
    }
    pub fn cursor_page_down(&mut self, _: &CursorPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageDown, CursorMove::Only, cx);
    }
    pub fn cursor_page_up(&mut self, _: &CursorPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step_cursor(Step::PageUp, CursorMove::Only, cx);
    }

    pub fn toggle_cursor_selection(&mut self, _: &ToggleCursorSelection, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let Some(ix) = self.tab().cursor_ix() else { return };
        let path = self.tab().entries[ix].path.clone();
        let t = self.tab_mut();
        let now = if t.selected.remove(&path) {
            false
        } else {
            t.selected.insert(path.clone());
            true
        };
        t.anchor = Some(path);
        let name = self.tab().entries[ix].name.clone();
        let n = self.tab().selected.len();
        self.announce(format!("{name} {}. {n} selected.", if now { "selected" } else { "deselected" }));
        cx.notify();
    }

    pub fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let t = self.tab_mut();
        t.selected = t.entries.iter().map(|e| e.path.clone()).collect();
        self.announce_selection();
        cx.notify();
    }

    pub fn clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        self.tab_mut().selected.clear();
        self.announce_selection();
        cx.notify();
    }

    /// Type-to-select: jump to the next item whose name starts with what was typed.
    pub fn type_to_select(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.list_focus.is_focused(window) || self.list_keys_blocked() || self.peek.is_some() {
            return;
        }
        let m = ev.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.type_time) > Duration::from_millis(1200) {
            self.type_buffer.clear();
        }
        if ev.keystroke.key == "space" && !m.shift && self.type_buffer.is_empty() {
            if !ev.is_held {
                self.open_peek(window, cx);
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let Some(ch) = ev.keystroke.key_char.as_deref() else { return };
        if ch.is_empty() || ch.chars().any(char::is_control) {
            return;
        }
        self.type_time = now;
        if ch == " " && self.type_buffer.is_empty() {
            return;
        }
        self.type_buffer.push_str(&ch.to_lowercase());
        let buffer = self.type_buffer.clone();
        let t = self.tab();
        let len = t.entries.len();
        if len == 0 {
            return;
        }
        // Repeating one letter cycles through matches; longer prefixes search from the cursor.
        let first = buffer.chars().next().unwrap();
        let repeat = buffer.chars().all(|c| c == first);
        let (needle, start) = if repeat {
            (first.to_string(), t.cursor_ix().map(|c| c + 1).unwrap_or(0))
        } else {
            (buffer.clone(), t.cursor_ix().unwrap_or(0))
        };
        let found = (0..len).map(|i| (start + i) % len).find(|&i| t.entries[i].name.to_lowercase().starts_with(&needle));
        if let Some(i) = found {
            self.move_cursor(i as isize, CursorMove::Select, cx);
            cx.stop_propagation();
        }
    }

    // ---- opening --------------------------------------------------------------------------------

    pub fn open_entries(&mut self, entries: Vec<Arc<Entry>>, window: &mut Window, cx: &mut Context<Self>) {
        if entries.iter().any(|e| e.original.is_some()) {
            self.notify_user("Items in the Recycle Bin can't be opened. Restore them first (right-click → Restore).", false);
            cx.notify();
            return;
        }
        let dirs: Vec<PathBuf> = entries.iter().filter(|e| e.is_dir).map(|e| e.path.clone()).collect();
        let files: Vec<PathBuf> = entries.iter().filter(|e| !e.is_dir).map(|e| e.path.clone()).collect();
        for f in &files {
            self.launch(f.clone());
        }
        if dirs.len() == 1 && files.is_empty() {
            let loc = Location::Dir(dirs[0].clone());
            self.navigate(loc, window, cx);
        } else if !dirs.is_empty() {
            for d in dirs {
                self.open_tab(Location::Dir(d), None, cx);
            }
            cx.notify();
        }
    }

    pub fn open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() || self.swallow_enter_until.take().is_some_and(|t| Instant::now() < t) {
            return;
        }
        let mut entries = self.selected_entries();
        if entries.is_empty() {
            if let Some(i) = self.tab().cursor_ix() {
                entries.push(self.tab().entries[i].clone());
            }
        }
        self.open_entries(entries, window, cx);
    }

    /// Opens a file with its default app on a worker thread and reports failures.
    pub fn launch(&mut self, path: PathBuf) {
        let tx = self.tx.clone();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.announce(format!("Opening {name}"));
        std::thread::spawn(move || {
            if let Err(e) = win::open_default(&path) {
                if e != "Cancelled." {
                    let _ = tx.send(Msg::Notice(format!("Couldn't open \"{name}\": {e}"), true));
                }
            }
        });
    }

    pub fn open_with(&mut self, path: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = win::open_with(&path) {
                if e != "Cancelled." {
                    let _ = tx.send(Msg::Notice(format!("Open with failed: {e}"), true));
                }
            }
        });
    }

    pub fn open_containing_folder(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = path.parent() {
            let loc = Location::Dir(parent.to_path_buf());
            self.navigate_with(loc, Some(path), window, cx);
        }
    }

    /// Re-runs the current search (same root and query).
    pub fn rerun_search(&mut self, cx: &mut Context<Self>) {
        if matches!(self.tab().location, Location::Search { .. }) {
            let ix = self.active;
            self.reload_tab(ix, false, cx);
            self.announce("Searching again");
        }
    }

    /// Leaves a search for the folder it searched.
    pub fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Location::Search { root, .. } = self.tab().location.clone() {
            self.navigate(Location::Dir(root), window, cx);
        }
    }

    // ---- new items & shell actions -----------------------------------------------------------

    /// New > Text document: creates "New Text Document.txt" (first free name) and renames it.
    pub fn new_text_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.tab().location.dir().map(Path::to_path_buf) else {
            self.notify_user("New files can only be created inside a folder.", true);
            return;
        };
        let name = if dir.join("New Text Document.txt").symlink_metadata().is_err() {
            "New Text Document.txt".to_string()
        } else {
            fs::unique_name(&dir, "New Text Document.txt", false)
        };
        match ops::create_file(&dir, &name) {
            Ok(path) => {
                self.undo_stack.push(UndoStep::NewFile { path: path.clone(), stamp: ops::stamp(&path, true) });
                if let Ok(md) = std::fs::symlink_metadata(&path) {
                    let entry = Arc::new(fs::entry_from(path.clone(), md));
                    let t = self.tab_mut();
                    t.all.push(entry.clone());
                    t.entries.push(entry);
                    t.selected.clear();
                    t.selected.insert(path.clone());
                    t.cursor = Some(path.clone());
                }
                self.start_rename(path, window, cx);
            }
            Err(e) => self.notify_user(format!("Couldn't create a text document: {e}"), true),
        }
        cx.notify();
    }

    /// Paste shortcut: makes a real .lnk for each file on the clipboard (never overwriting).
    pub fn paste_shortcut(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.tab().location.dir().map(Path::to_path_buf) else { return };
        let Some((paths, _)) = win::clipboard_files() else {
            self.notify_user("There are no files on the clipboard.", false);
            cx.notify();
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut made = 0;
            let mut errors = Vec::new();
            for target in &paths {
                let base = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| fs::drive_label(target));
                let wanted = format!("{base} - Shortcut.lnk");
                let name = if dir.join(&wanted).symlink_metadata().is_err() { wanted } else { fs::unique_name(&dir, &wanted, false) };
                match shell::create_shortcut(target, &dir.join(&name)) {
                    Ok(()) => made += 1,
                    Err(e) => errors.push(format!("{base}: {e}")),
                }
            }
            let text = if errors.is_empty() {
                format!("Created {made} shortcut{}.", if made == 1 { "" } else { "s" })
            } else {
                format!("Created {made} shortcut(s). Problems: {}", errors.join("; "))
            };
            let _ = tx.send(Msg::Notice(text, !errors.is_empty()));
        });
    }

    pub fn open_terminal(&mut self, dir: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (text, error) = match shell::open_terminal(&dir) {
                Ok(name) => (format!("Opened {name} in {}", dir.display()), false),
                Err(e) => (e, true),
            };
            let _ = tx.send(Msg::Notice(text, error));
        });
    }

    /// Windows' own context menu for the selection (or the folder background) at a window
    /// position. Runs on its own thread; the result comes back as a message.
    pub fn shell_menu_at(&mut self, position: Point<Pixels>, use_selection: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        let selection: Vec<PathBuf> = self.selected_entries().into_iter().filter(|e| e.is_real()).map(|e| e.path.clone()).collect();
        let target = if use_selection && !selection.is_empty() {
            shell::MenuTarget::Items(selection.clone())
        } else if use_selection && !self.tab().selected.is_empty() {
            self.notify_user("Windows' menu isn't available for drives, shares or Recycle Bin items here.", true);
            cx.notify();
            return;
        } else if let Some(d) = self.tab().location.dir() {
            shell::MenuTarget::Background(d.to_path_buf())
        } else {
            self.notify_user("Windows' menu is only available inside a folder.", true);
            cx.notify();
            return;
        };
        let (x, y) = win::client_to_screen(window, position);
        let tx = self.tx.clone();
        let (_, shift) = win::modifier_keys();
        self.announce("Windows menu");
        shell::show_shell_menu(target, x, y, shift, move |result| {
            let _ = tx.send(Msg::ShellMenuDone { result, paths: selection });
        });
    }

    pub fn shell_menu_key(&mut self, _: &ShellMenu, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.cursor_menu_position();
        self.shell_menu_at(pos, true, window, cx);
    }

    // ---- Recycle Bin ----------------------------------------------------------------------------

    /// Restores items deleted from `originals` (at or after `since`) from the Recycle Bin.
    pub fn restore_paths(&mut self, originals: Vec<PathBuf>, since: std::time::SystemTime) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let items = shell::recycle_bin_items();
            let results = originals
                .into_iter()
                .map(|o| {
                    let r = match shell::find_recycled(&items, &o, since) {
                        Some(item) => shell::restore_recycled(&item),
                        None => Err("It isn't in the Recycle Bin any more (restored or emptied already).".into()),
                    };
                    (o, r)
                })
                .collect();
            let _ = tx.send(Msg::RestoreDone { results });
        });
    }

    /// Restores a finished Recycle operation's items (the op row's Restore button).
    pub fn restore_op(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(e) = self.ops.iter().find(|e| e.op.id == id) else { return };
        let originals: Vec<PathBuf> = e.status.results.iter().filter(|r| r.outcome == Outcome::Done).map(|r| r.source.clone()).collect();
        let since = e.started - Duration::from_secs(2);
        // Restoring makes the matching undo step moot.
        self.undo_stack.retain(|u| !matches!(u, UndoStep::Recycle { originals: o, .. } if *o == originals));
        self.restore_paths(originals, since);
        self.announce("Restoring from the Recycle Bin…");
        cx.notify();
    }

    /// Restores the selected items of a Recycle Bin tab.
    pub fn restore_selected(&mut self) {
        let items: Vec<shell::RecycledItem> = self.selected_entries().iter().filter_map(|e| self.recycled.get(&e.path).cloned()).collect();
        if items.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let results = items.iter().map(|i| (i.original.clone(), shell::restore_recycled(i))).collect();
            let _ = tx.send(Msg::RestoreDone { results });
        });
    }

    pub fn purge_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items: Vec<shell::RecycledItem> = self.selected_entries().iter().filter_map(|e| self.recycled.get(&e.path).cloned()).collect();
        if items.is_empty() {
            return;
        }
        let n = items.len();
        let what = if n == 1 {
            format!("\"{}\"", items[0].original.file_name().map(|s| s.to_string_lossy()).unwrap_or_default())
        } else {
            format!("these {n} items")
        };
        let message = format!("Permanently delete {what}? {} can't be restored afterwards.", if n == 1 { "It" } else { "They" });
        let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            let items = items.clone();
            let tx = this.tx.clone();
            std::thread::spawn(move || {
                let errors: Vec<String> =
                    items.iter().filter_map(|i| shell::purge_recycled(i).err().map(|e| format!("{}: {e}", i.original.display()))).collect();
                let text = if errors.is_empty() { "Permanently deleted from the Recycle Bin.".to_string() } else { errors.join("; ") };
                let _ = tx.send(Msg::Notice(text, !errors.is_empty()));
            });
            for ix in 0..this.tabs.len() {
                if this.tabs[ix].location == Location::RecycleBin {
                    this.tabs[ix].pending_view = Some(ViewState::default());
                    this.reload_tab(ix, true, cx);
                }
            }
        });
        self.open_modal(
            Modal::Confirm { title: "Delete permanently?".into(), message, confirm: "Delete permanently".into(), danger: true, on_confirm },
            window,
            cx,
        );
    }

    fn finish_restore(&mut self, results: Vec<(PathBuf, Result<PathBuf, String>)>, cx: &mut Context<Self>) {
        let ok: Vec<PathBuf> = results.iter().filter_map(|(_, r)| r.as_ref().ok().cloned()).collect();
        let failed: Vec<String> = results
            .iter()
            .filter_map(|(o, r)| r.as_ref().err().map(|e| format!("{}: {e}", o.file_name().map(|s| s.to_string_lossy()).unwrap_or_default())))
            .collect();
        let mut text = format!("Restored {} item{}.", ok.len(), if ok.len() == 1 { "" } else { "s" });
        if !failed.is_empty() {
            text.push_str(&format!(" Not restored: {}", failed.join("; ")));
        }
        self.notify_user(text, !failed.is_empty());
        let parents: Vec<PathBuf> = ok.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
        for ix in 0..self.tabs.len() {
            let hit = match &self.tabs[ix].location {
                Location::RecycleBin => true,
                Location::Dir(d) => parents.iter().any(|p| fs::same_path_lexical(p, d)),
                _ => false,
            };
            if hit {
                if let Location::Dir(d) = &self.tabs[ix].location {
                    let sel: Vec<PathBuf> = ok.iter().filter(|p| p.parent().is_some_and(|x| fs::same_path_lexical(x, d))).cloned().collect();
                    if !sel.is_empty() {
                        self.tabs[ix].pending_view = Some(ViewState { cursor: sel.first().cloned(), selected: sel, scroll: None });
                    }
                }
                self.reload_tab(ix, true, cx);
            }
        }
        cx.notify();
    }

    // ---- breadcrumbs & sidebar tree -------------------------------------------------------------

    /// Lists subfolders of `dir` in the background; `menu_at` opens them as a menu.
    pub fn list_children(&mut self, dir: PathBuf, menu_at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let vis = self.prefs(cx).visibility();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let list = list_subfolders(&dir, vis);
            let _ = tx.send(Msg::Children { dir, list, menu_at });
        });
    }

    fn open_children_menu(&mut self, dir: PathBuf, list: Result<Vec<PathBuf>, String>, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.tab().location.dir().map(Path::to_path_buf);
        let mut items: Vec<MenuItem> = match list {
            Ok(children) => {
                let total = children.len();
                let mut v: Vec<MenuItem> = children
                    .into_iter()
                    .take(300)
                    .map(|c| {
                        let here = current.as_deref().is_some_and(|cur| fs::is_within(cur, &c));
                        let label = c.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        item(label, move |this: &mut Explorer, w, cx| this.navigate(Location::Dir(c.clone()), w, cx)).checked(here)
                    })
                    .collect();
                if total > 300 {
                    v.push(item(format!("… {} more (type in the address bar)", total - 300), |_, _, _| {}).enabled(false));
                }
                v
            }
            Err(e) => vec![item(e, |_, _, _| {}).enabled(false)],
        };
        if items.is_empty() {
            items.push(item("(No subfolders)", |_, _, _| {}).enabled(false));
        }
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| fs::drive_label(&dir));
        self.open_menu(&format!("Folders in {name}"), pos, items, window, cx);
    }

    pub fn toggle_tree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let node = self.tree.entry(path.clone()).or_default();
        node.expanded = !node.expanded;
        let load = node.expanded && node.children.is_none() && !node.loading;
        if load {
            node.loading = true;
            self.list_children(path, None, cx);
        }
        cx.notify();
    }

    /// Loads children of expanded nodes that were invalidated.
    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let todo: Vec<PathBuf> =
            self.tree.iter().filter(|(_, n)| n.expanded && n.children.is_none() && !n.loading).map(|(p, _)| p.clone()).collect();
        for p in todo {
            if let Some(n) = self.tree.get_mut(&p) {
                n.loading = true;
            }
            self.list_children(p, None, cx);
        }
    }

    /// With "Expand tree to current folder", opens the sidebar tree down to the current folder.
    fn reveal_in_tree(&mut self, cx: &mut Context<Self>) {
        if !self.prefs(cx).tree_follow {
            return;
        }
        let Some(cur) = self.tab().location.dir().map(Path::to_path_buf) else { return };
        if fs::unc_server(&cur).is_some() {
            return;
        }
        let roots: Vec<PathBuf> =
            self.prefs(cx).pins.iter().cloned().chain(self.drives.iter().filter(|d| d.connected).map(|d| d.root.clone())).collect();
        let Some(root) = roots.into_iter().filter(|r| fs::is_within(&cur, r)).max_by_key(|r| r.components().count()) else { return };
        let mut chain: Vec<PathBuf> = cur.ancestors().skip(1).take_while(|a| fs::is_within(a, &root)).map(Path::to_path_buf).collect();
        chain.reverse();
        for p in chain {
            self.tree.entry(p).or_default().expanded = true;
        }
        self.refresh_tree(cx);
    }

    /// Everything the sidebar lists, in order (also the keyboard order).
    pub fn sidebar_targets(&self, cx: &App) -> Vec<SidebarTarget> {
        let prefs = cx.global::<Prefs>();
        let mut out = Vec::new();
        if let Some(home) = dirs::home_dir() {
            out.push(SidebarTarget { location: Location::Dir(home), label: "Home".into(), depth: 0, pin: None, tree: false, kind: SidebarKind::Home });
        }
        for (i, pin) in prefs.pins.iter().enumerate() {
            let label = pin.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| pin.display().to_string());
            out.push(SidebarTarget { location: Location::Dir(pin.clone()), label, depth: 0, pin: Some(i), tree: true, kind: SidebarKind::Pin });
            self.tree_children(pin, 1, &mut out);
        }
        out.push(SidebarTarget { location: Location::RecycleBin, label: "Recycle Bin".into(), depth: 0, pin: None, tree: false, kind: SidebarKind::RecycleBin });
        out.push(SidebarTarget { location: Location::ThisPc, label: "This PC".into(), depth: 0, pin: None, tree: false, kind: SidebarKind::ThisPc });
        for d in &self.drives {
            out.push(SidebarTarget { location: Location::Dir(d.root.clone()), label: d.display_name(), depth: 0, pin: None, tree: d.connected, kind: SidebarKind::Drive });
            self.tree_children(&d.root, 1, &mut out);
        }
        out
    }

    fn tree_children(&self, dir: &Path, depth: usize, out: &mut Vec<SidebarTarget>) {
        let Some(node) = self.tree.get(dir) else { return };
        if !node.expanded || depth > 24 {
            return;
        }
        if let Some(Ok(children)) = &node.children {
            for c in children.iter().take(500) {
                let label = c.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                out.push(SidebarTarget { location: Location::Dir(c.clone()), label, depth, pin: None, tree: true, kind: SidebarKind::Tree });
                self.tree_children(c, depth + 1, out);
            }
        }
    }

    pub fn sidebar_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        if targets.is_empty() {
            return;
        }
        self.sidebar_cursor = (self.sidebar_cursor as isize + delta).clamp(0, targets.len() as isize - 1) as usize;
        let t = &targets[self.sidebar_cursor];
        let state = if t.location == self.tab().location { ", current location" } else { "" };
        let text = format!("{}{state}", t.label);
        self.announce(text);
        cx.notify();
    }

    pub fn sidebar_next(&mut self, _: &SidebarNext, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_step(1, cx);
    }
    pub fn sidebar_prev(&mut self, _: &SidebarPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_step(-1, cx);
    }
    pub fn sidebar_open(&mut self, _: &SidebarOpen, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.sidebar_targets(cx).get(self.sidebar_cursor).cloned() {
            self.navigate(t.location, window, cx);
            window.focus(&self.sidebar_focus, cx);
        }
    }
    pub fn sidebar_expand(&mut self, _: &SidebarExpand, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(SidebarTarget { location: Location::Dir(p), tree: true, .. }) = self.sidebar_targets(cx).get(self.sidebar_cursor).cloned() {
            if !self.tree.get(&p).is_some_and(|n| n.expanded) {
                self.toggle_tree(p, cx);
            } else {
                self.sidebar_step(1, cx);
            }
        }
    }
    pub fn sidebar_collapse(&mut self, _: &SidebarCollapse, _: &mut Window, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        let Some(t) = targets.get(self.sidebar_cursor).cloned() else { return };
        if let Location::Dir(p) = &t.location {
            if self.tree.get(p).is_some_and(|n| n.expanded) {
                self.toggle_tree(p.clone(), cx);
                return;
            }
        }
        // Already collapsed: go to the parent node.
        if t.depth > 0 {
            if let Some(parent) = targets[..self.sidebar_cursor].iter().rposition(|x| x.depth + 1 == t.depth) {
                self.sidebar_cursor = parent;
                cx.notify();
            }
        }
    }

    pub fn move_pin(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let n = self.prefs(cx).pins.len();
        if from >= n || to >= n || from == to {
            return;
        }
        self.update_prefs(cx, |p| {
            let pin = p.pins.remove(from);
            p.pins.insert(to, pin);
        });
        let name = self.prefs(cx).pins[to].file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        self.announce(format!("Moved {name} to position {} of {n}", to + 1));
    }

    fn pin_key_move(&mut self, up: bool, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        let Some(Some(i)) = targets.get(self.sidebar_cursor).map(|t| t.pin) else { return };
        let to = if up { i.checked_sub(1) } else { Some(i + 1) };
        if let Some(to) = to {
            self.move_pin(i, to, cx);
            if let Some(pos) = self.sidebar_targets(cx).iter().position(|t| t.pin == Some(to)) {
                self.sidebar_cursor = pos;
            }
        }
    }
    pub fn pin_up(&mut self, _: &PinUp, _: &mut Window, cx: &mut Context<Self>) {
        self.pin_key_move(true, cx);
    }
    pub fn pin_down(&mut self, _: &PinDown, _: &mut Window, cx: &mut Context<Self>) {
        self.pin_key_move(false, cx);
    }

    // ---- panes ------------------------------------------------------------------------------------

    /// F6 / Shift+F6: address bar → filter → navigation pane → file list.
    fn cycle_pane(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab().location == Location::Settings {
            self.editing_path = false;
            self.completions.clear();
            if self.sidebar_focus.contains_focused(window, cx) {
                window.focus(&self.list_focus, cx);
            } else {
                window.focus(&self.sidebar_focus, cx);
            }
            cx.notify();
            return;
        }
        let current = if self.editing_path {
            0
        } else if self.filter_input.read(cx).focus_handle(cx).contains_focused(window, cx) {
            1
        } else if self.sidebar_focus.contains_focused(window, cx) {
            2
        } else {
            3
        };
        let next = if forward { (current + 1) % 4 } else { (current + 3) % 4 };
        if current == 0 {
            self.editing_path = false;
            self.completions.clear();
        }
        match next {
            0 => self.edit_path(&EditPath, window, cx),
            1 => {
                self.focus_filter(&FocusFilter, window, cx);
                self.announce("Filter");
            }
            2 => {
                let here = self.sidebar_targets(cx).iter().position(|t| t.location == self.tab().location);
                if let Some(i) = here {
                    self.sidebar_cursor = i;
                }
                window.focus(&self.sidebar_focus, cx);
                self.announce("Navigation pane. Up and Down to move, Enter to open, Right / Left to expand or collapse.");
            }
            _ => {
                window.focus(&self.list_focus, cx);
                let title = self.tab().location.title();
                self.announce(format!("Files in {title}"));
            }
        }
        cx.notify();
    }

    pub fn focus_next_pane(&mut self, _: &FocusNextPane, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_pane(true, window, cx);
    }
    pub fn focus_prev_pane(&mut self, _: &FocusPrevPane, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_pane(false, window, cx);
    }

    pub fn toggle_preview(&mut self, _: &TogglePreview, _: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| {
            p.preview_pane = !p.preview_pane;
            if p.preview_pane {
                p.details_pane = false;
            }
        });
        let on = self.prefs(cx).preview_pane;
        self.announce(if on { "Preview pane shown" } else { "Preview pane hidden" });
    }

    pub fn toggle_details_pane(&mut self, _: &ToggleDetailsPane, _: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| {
            p.details_pane = !p.details_pane;
            if p.details_pane {
                p.preview_pane = false;
            }
        });
        let on = self.prefs(cx).details_pane;
        self.announce(if on { "Details pane shown" } else { "Details pane hidden" });
    }

    fn single_selected_entry(&self) -> Option<Arc<Entry>> {
        let tab = self.tab();
        if tab.selected.len() != 1 {
            return None;
        }
        let path = tab.selected.iter().next()?;
        tab.index_of(path).map(|ix| tab.entries[ix].clone())
    }

    fn open_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() || self.menu.is_some() || cx.has_active_drag() {
            return;
        }
        let Some(entry) = self.single_selected_entry().filter(|e| e.is_real()) else { return };
        if self.tab().cursor.as_ref() != Some(&entry.path) {
            if let Some(index) = self.tab().index_of(&entry.path) {
                self.move_cursor(index as isize, CursorMove::Select, cx);
            }
        }
        if self.peek.is_some() {
            return;
        }
        let owner = window.window_handle();
        let session = self.next_peek_session;
        self.next_peek_session += 1;
        self.peek = Some(Peek { session, shown: false, tab: self.tab().id, location: self.tab().location.clone(), path: entry.path.clone(), owner, window: None });
        self.peek_bounds.set(None);
        self.peek_header_hovered = false;
        self.peek_transport_hovered = false;
        self.peek_scroll = ScrollHandle::new();
        self.type_buffer.clear();
        let explorer = cx.entity();
        let display = window.display(cx).map(|display| display.id());
        let owner_hwnd = win::native_window_id(window);
        cx.defer(move |cx| Self::show_peek_window(explorer, session, owner_hwnd, display, cx));
        self.announce(format!("Peek: {}", entry.name));
        cx.notify();
    }

    /// Creates the hidden Peek window that every open reuses.
    fn create_peek_window(explorer: &Entity<Self>, owner_hwnd: isize, display: Option<DisplayId>, cx: &mut App) -> Option<(WindowHandle<crate::view::PeekWindow>, isize)> {
        if let Some(existing) = explorer.read(cx).peek_window {
            return Some(existing);
        }
        let initial = size(px(560.), px(320.));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, initial, cx))),
            display_id: display,
            kind: WindowKind::PopUp,
            titlebar: None,
            focus: false,
            show: false,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        let mut hwnd = 0;
        let result = cx.open_window(options, |window, cx| {
            win::own_peek_window(window, owner_hwnd);
            hwnd = win::native_window_id(window);
            let weak = explorer.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                if let Some(explorer) = weak.upgrade() {
                    explorer.update(cx, |this, cx| this.close_peek(window, cx));
                    return false;
                }
                true
            });
            cx.new(|cx| crate::view::PeekWindow::new(explorer, owner_hwnd, window, cx))
        });
        match result {
            Ok(handle) => {
                explorer.update(cx, |this, _| this.peek_window = Some((handle, hwnd)));
                Some((handle, hwnd))
            }
            Err(error) => {
                explorer.update(cx, |this, cx| {
                    if this.peek.take().is_some() {
                        this.notify_user(format!("Couldn't open Peek: {error}"), true);
                    }
                    cx.notify();
                });
                None
            }
        }
    }

    /// Sizes, places and fills the hidden Peek window before showing it, so the first visible
    /// frame is already final.
    fn show_peek_window(explorer: Entity<Self>, session: u64, owner_hwnd: isize, display: Option<DisplayId>, cx: &mut App) {
        if explorer.read(cx).peek_session() != Some(session) || explorer.read(cx).peek_index().is_none() {
            return;
        }
        let Some((handle, hwnd)) = Self::create_peek_window(&explorer, owner_hwnd, display, cx) else { return };
        let placed = handle.update(cx, |view, window, cx| view.prepare(session, window, cx));
        if !matches!(placed, Ok(Some(_))) {
            explorer.update(cx, |this, cx| {
                if placed.is_err() {
                    // The window went away underneath us; build a fresh one next time.
                    this.peek_window = None;
                }
                this.dismiss_peek_window(cx);
                cx.notify();
            });
            return;
        }
        let focus = explorer.read(cx).peek_focus.clone();
        let _ = handle.update(cx, |_, window, cx| window.focus(&focus, cx));
        explorer.update(cx, |this, cx| {
            if let Some(peek) = &mut this.peek {
                peek.window = Some(handle.into());
            }
            cx.notify();
        });
        let weak = explorer.downgrade();
        cx.spawn(async move |cx| {
            // A video's frame size arrives once Media Foundation opens it; showing before that
            // flashed a default-sized black window that then jumped to the real size.
            let started = Instant::now();
            loop {
                let waiting = weak.read_with(cx, |this, _| {
                    if this.peek_session() != Some(session) {
                        return None;
                    }
                    Some(this.peek_playback.as_ref().is_some_and(|playback| playback.waiting_for_video_size()))
                });
                match waiting {
                    Ok(Some(true)) if started.elapsed() < PEEK_SHOW_WAIT => {
                        cx.background_executor().timer(Duration::from_millis(5)).await;
                    }
                    Ok(Some(_)) => break,
                    _ => return,
                }
            }
            let Ok(Some((width, height))) = handle.update(cx, |view, window, cx| view.prepare(session, window, cx)) else { return };
            // Native resize/show re-enter GPUI's window procedure, so run them outside any update.
            win::center_peek_hwnd(hwnd, owner_hwnd, width, height);
            let still_current = weak.update(cx, |this, _| {
                if this.peek_session() != Some(session) || this.peek_index().is_none() {
                    return false;
                }
                this.peek.as_mut().unwrap().shown = true;
                true
            }).unwrap_or(false);
            if still_current {
                win::show_peek_hwnd(hwnd);
                let _ = handle.update(cx, |_, window, _| window.refresh());
            }
        }).detach();
    }

    pub fn peek_session(&self) -> Option<u64> {
        self.peek.as_ref().map(|peek| peek.session)
    }

    pub fn peek_is_shown(&self) -> bool {
        self.peek.as_ref().is_some_and(|peek| peek.shown)
    }

    pub fn shown_peek_session(&self) -> Option<u64> {
        self.peek.as_ref().filter(|peek| peek.shown).map(|peek| peek.session)
    }

    pub fn peek_index(&self) -> Option<usize> {
        let peek = self.peek.as_ref()?;
        let tab = self.tab();
        if peek.tab != tab.id || peek.location != tab.location || self.modal.is_some() || self.menu.is_some()
            || tab.selected.len() != 1 || !tab.selected.contains(&peek.path)
        {
            return None;
        }
        tab.index_of(&peek.path)
    }

    pub fn peek_neighbor(&self, index: usize, forward: bool) -> Option<usize> {
        let entries = &self.tab().entries;
        if forward {
            (index + 1..entries.len()).find(|&i| entries[i].is_real())
        } else {
            (0..index).rev().find(|&i| entries[i].is_real())
        }
    }

    pub fn step_peek(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.peek_index().and_then(|i| self.peek_neighbor(i, forward)) else { return };
        let entry = self.tab().entries[next].clone();
        self.stop_peek_playback();
        if self.peek_controls[4..].iter().any(|control| control.is_focused(window)) {
            window.focus(&self.peek_focus, cx);
        }
        if let Some(peek) = &mut self.peek {
            peek.path = entry.path.clone();
        }
        self.peek_scroll = ScrollHandle::new();
        self.move_cursor(next as isize, CursorMove::Select, cx);
        if self.tab().pending_view.is_some() {
            // A refresh already in flight should restore the item the user just picked.
            let mut view = self.tab().capture_view();
            view.scroll = None;
            self.tab_mut().pending_view = Some(view);
        }
        self.announce(format!("Peek: {}", entry.name));
    }

    pub fn close_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(peek) = self.peek.take() {
            // Hide now, before playback stops: a deferred hide let the controls linger for a
            // frame after the video window had already gone.
            win::hide_peek_hwnd(win::native_window_id(window));
            self.stop_peek_playback();
            let focus = self.list_focus.clone();
            cx.defer(move |cx| {
                // Hiding an owned popup hands activation back to its owner on its own.
                let _ = peek.owner.update(cx, |_, owner, cx| {
                    owner.focus(&focus, cx);
                    owner.refresh();
                });
            });
            self.announce_selection();
            cx.notify();
        }
    }

    fn stop_peek_playback(&mut self) {
        self.peek_playback = None;
        self.peek_media_status = media::Status::default();
        self.peek_transport_until = None;
    }

    pub fn toggle_peek_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.peek_index() else { return };
        let entry = &self.tab().entries[index];
        let Some(Preview { entry: preview_entry, content: PreviewContent::Media(kind), .. }) = &self.preview else { return };
        if !Arc::ptr_eq(entry, preview_entry) {
            return;
        }
        if let Some(playback) = &self.peek_playback {
            if self.peek_media_status.error.is_none() {
                playback.send(media::Command::Toggle);
                return;
            }
        }
        self.start_peek_playback(entry.path.clone(), *kind, window);
        cx.notify();
    }

    fn start_peek_playback(&mut self, path: PathBuf, kind: media::Kind, window: &Window) {
        let result = media::Playback::start(path, kind, window);
        self.stop_peek_playback();
        self.peek_transport_until = Some(Instant::now() + PEEK_TRANSPORT_GRACE);
        match result {
            Ok(playback) => self.peek_playback = Some(playback),
            Err(error) => self.peek_media_status.error = Some(error),
        }
    }

    pub fn seek_peek(&self, seconds: f64) {
        if let Some(playback) = &self.peek_playback {
            playback.send(media::Command::Seek(seconds));
        }
    }

    pub fn set_peek_volume(&self, volume: u8) {
        if let Some(playback) = &self.peek_playback {
            playback.send(media::Command::Volume(volume.min(100)));
        }
    }

    pub fn open_peek_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.peek_index() else { return };
        let entry = self.tab().entries[index].clone();
        let Some(owner) = self.peek.as_ref().map(|peek| peek.owner) else { return };
        let explorer = cx.weak_entity();
        self.close_peek(window, cx);
        cx.defer(move |cx| {
            let _ = owner.update(cx, |_, window, cx| {
                if let Some(explorer) = explorer.upgrade() {
                    explorer.update(cx, |this, cx| this.open_entries(vec![entry], window, cx));
                }
            });
        });
    }

    pub fn forward_peek_action<A: Action>(&mut self, action: &A, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(owner) = self.peek.as_ref().map(|peek| peek.owner) {
            let action = action.boxed_clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |_, window, cx| window.dispatch_action(action, cx));
            });
        }
    }

    pub fn peek_next_control(&mut self, _: &PeekNextControl, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_peek_control(true, window, cx);
    }

    pub fn peek_previous_control(&mut self, _: &PeekPreviousControl, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_peek_control(false, window, cx);
    }

    fn focus_peek_control(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.peek_index() else { return };
        let enabled = self.peek_controls_enabled(index);
        let current = self.peek_controls.iter().position(|handle| handle.is_focused(window));
        let count = self.peek_controls.len();
        let start = current.unwrap_or(if forward { count - 1 } else { 0 });
        let next = (1..=count)
            .map(|n| (start + if forward { n } else { count - n }) % count)
            .find(|&i| enabled[i]);
        if let Some(next) = next {
            window.focus(&self.peek_controls[next], cx);
            cx.notify();
        }
    }

    pub fn peek_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.peek_index().is_none() {
            return;
        }
        let m = ev.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        match ev.keystroke.key.as_str() {
            "space" | "escape" if !m.shift => {
                if !ev.is_held {
                    self.close_peek(window, cx);
                }
            }
            "up" | "down" if !m.shift => self.step_peek(ev.keystroke.key == "down", window, cx),
            "left" | "right" if !m.shift && self.peek_media_status.ready => {
                let forward = ev.keystroke.key == "right";
                if self.peek_controls[7].is_focused(window) {
                    let offset = if forward { 5 } else { -5 };
                    self.set_peek_volume((i16::from(self.peek_media_status.volume) + offset).clamp(0, 100) as u8);
                } else {
                    let offset = if forward { 5.0 } else { -5.0 };
                    self.seek_peek(self.peek_media_status.position + offset);
                }
            }
            "enter" if !m.shift && self.peek_focus.is_focused(window) => {
                if !ev.is_held {
                    self.open_peek_item(window, cx);
                }
            }
            "pageup" | "pagedown" if !m.shift => {
                let mut offset = self.peek_scroll.offset();
                let page = self.peek_scroll.bounds().size.height * 0.9;
                offset.y += if ev.keystroke.key == "pageup" { page } else { -page };
                self.peek_scroll.set_offset(offset);
                cx.notify();
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    pub fn peek_controls_enabled(&self, index: usize) -> [bool; 8] {
        let media = self.preview.as_ref().is_some_and(|p| matches!(p.content, PreviewContent::Media(_)));
        let ready = media && self.peek_media_status.ready && self.peek_media_status.error.is_none();
        let loading = self.peek_playback.is_some() && !ready && self.peek_media_status.error.is_none();
        [self.peek_neighbor(index, false).is_some(), self.peek_neighbor(index, true).is_some(), true, true,
            media && !loading, ready, ready, ready]
    }

    /// Reconciles the overlay and loads one shared preview for the current selection.
    pub fn sync_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.peek.is_some() && self.peek_index().is_none() {
            self.dismiss_peek_window(cx);
        }
        let entry = (self.peek.is_some() || self.prefs(cx).preview_pane)
            .then(|| self.single_selected_entry())
            .flatten();
        if let Some(entry) = entry {
            if let Some(preview) = self.preview.as_mut().filter(|p| same_preview_entry(&p.entry, &entry)) {
                preview.entry = entry;
            } else {
                if self.preview.is_some() {
                    self.stop_peek_playback();
                }
                self.preview = None;
                let key = self.next_preview_key;
                self.next_preview_key += 1;
                let cancel = Arc::new(AtomicBool::new(false));
                let content = match preview_kind(&entry) {
                    PreviewKind::Read(read) => {
                        let image_bounds = if matches!(read, PreviewRead::Image) {
                            // The preview pane and Peek share the texture across monitors.
                            win::preview_image_pixel_bounds()
                        } else {
                            None
                        };
                        let tx = self.tx.clone();
                        let jobs = self.preview_jobs.get_or_insert_with(|| start_preview_worker(tx));
                        let _ = jobs.force_send(Some(PreviewJob { key, entry: entry.clone(), read, image_bounds, cancel: cancel.clone() }));
                        match read {
                            PreviewRead::Folder => PreviewContent::Folder { stats: None, measuring: true },
                            _ => PreviewContent::Loading,
                        }
                    }
                    PreviewKind::Ready(content) => {
                        self.discard_pending_preview();
                        content
                    }
                };
                self.preview = Some(Preview { key, entry, content, cancel });
            }
        } else if self.preview.take().is_some() {
            self.discard_pending_preview();
        }

        let image = self.preview.as_ref().and_then(|p| match &p.content {
            PreviewContent::Image { image, .. } => Some(image),
            _ => None,
        });
        if self.preview_image.as_ref().is_some_and(|old| image.is_none_or(|new| !Arc::ptr_eq(old, new))) {
            cx.drop_image(self.preview_image.take().unwrap(), Some(window));
        }
        self.preview_image = image.cloned();
    }

    fn dismiss_peek_window(&mut self, cx: &mut Context<Self>) {
        if let Some(peek) = self.peek.take() {
            self.stop_peek_playback();
            let owner = peek.owner;
            if peek.window.is_some() {
                // Can run mid-render of Peek, so hide outside the current update.
                if let Some((_, hwnd)) = self.peek_window {
                    cx.spawn(async move |this, cx| {
                        // The shared HWND may already belong to a newer opening.
                        if this.read_with(cx, |this, _| !this.peek_is_shown()).unwrap_or(false) {
                            win::hide_peek_hwnd(hwnd);
                        }
                    }).detach();
                }
                cx.defer(move |cx| {
                    let _ = owner.update(cx, |_, owner, _| owner.refresh());
                });
            }
        }
    }

    pub fn start_peek_media(&mut self, window: &Window) {
        if self.peek_playback.is_none() && self.peek_media_status.error.is_none() {
            if let Some(Preview { entry, content: PreviewContent::Media(kind), .. }) = &self.preview {
                self.start_peek_playback(entry.path.clone(), *kind, window);
            }
        }
    }

    fn discard_pending_preview(&self) {
        if let Some(jobs) = &self.preview_jobs {
            let _ = jobs.force_send(None);
        }
    }

    pub fn cursor_menu_position(&self) -> Point<Pixels> {
        let b = self.list_bounds.get();
        let g = self.grid();
        let cell = g.cell(self.tab().cursor_ix().unwrap_or(0));
        let offset = self.tab().scroll_offset().y;
        let y = (b.origin.y + cell.bottom() + offset).clamp(b.origin.y, b.origin.y + b.size.height);
        point(b.origin.x + cell.left() + px(32.), y)
    }


    // ---- address bar -----------------------------------------------------------------------------

    pub fn edit_path(&mut self, _: &EditPath, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.tab().location.edit_text();
        self.editing_path = true;
        self.completions.clear();
        self.completion_ix = None;
        self.suppress_path_change = true;
        self.path_input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.select_all(window, cx);
            state.focus(window, cx);
        });
        self.suppress_path_change = false;
        cx.notify();
    }

    /// Lists matching folders on a worker thread (slow shares never block typing).
    fn update_completions(&mut self, cx: &mut Context<Self>) {
        let text = self.path_input.read(cx).value().to_string();
        let current = self.tab().location.dir().map(Path::to_path_buf);
        self.completion_gen += 1;
        let generation = self.completion_gen;
        if text.trim().is_empty() {
            self.completions.clear();
            self.completion_ix = None;
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let list = fs::completions(&text, current.as_deref(), 12);
            let _ = tx.send(Msg::Completions { generation, list });
        });
    }

    pub fn completion_next(&mut self, _: &CompletionNext, _: &mut Window, cx: &mut Context<Self>) {
        if !self.completions.is_empty() {
            self.completion_ix = Some(self.completion_ix.map_or(0, |i| (i + 1) % self.completions.len()));
            if let Some(c) = self.completion_ix.and_then(|i| self.completions.get(i)) {
                self.announcement = c.clone();
            }
            cx.notify();
        }
    }

    pub fn completion_prev(&mut self, _: &CompletionPrev, _: &mut Window, cx: &mut Context<Self>) {
        let n = self.completions.len();
        if n > 0 {
            self.completion_ix = Some(self.completion_ix.map_or(n - 1, |i| (i + n - 1) % n));
            if let Some(c) = self.completion_ix.and_then(|i| self.completions.get(i)) {
                self.announcement = c.clone();
            }
            cx.notify();
        }
    }

    pub fn accept_completion(&mut self, _: &AcceptCompletion, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.completions.get(self.completion_ix.unwrap_or(0)).cloned() else { return };
        self.set_path_text(&text, window, cx);
        self.update_completions(cx);
        cx.notify();
    }

    pub fn pick_completion(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.completions.get(ix).cloned() {
            self.go_to_typed_path(&text, window, cx);
        }
    }

    fn set_path_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_path_change = true;
        let len = text.len();
        let text = text.to_string();
        self.path_input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.set_selected_range(len..len, cx);
        });
        self.suppress_path_change = false;
    }

    pub fn cancel_edit(&mut self, _: &CancelEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_path = false;
        self.completions.clear();
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// Navigates to what was typed in the address bar, reporting anything that can't be opened.
    pub fn go_to_typed_path(&mut self, raw: &str, window: &mut Window, cx: &mut Context<Self>) {
        let raw = raw.trim();
        self.completions.clear();
        if raw.is_empty() || raw.eq_ignore_ascii_case("this pc") {
            self.navigate(Location::ThisPc, window, cx);
            window.focus(&self.list_focus, cx);
            return;
        }
        let expanded = fs::expand_env(raw.trim_matches('"'));
        if let Some(server) = fs::bare_server(&expanded) {
            self.navigate(Location::Server(server), window, cx);
            window.focus(&self.list_focus, cx);
            return;
        }
        let current = self.tab().location.dir().map(Path::to_path_buf);
        let path = fs::resolve_input(raw, current.as_deref());
        // Probe the path off the UI thread; a dead network path can take many seconds.
        self.typed_gen += 1;
        let generation = self.typed_gen;
        let tx = self.tx.clone();
        let raw = raw.to_string();
        self.announce(format!("Opening {}…", path.display()));
        std::thread::spawn(move || {
            let result = match std::fs::metadata(&path) {
                Ok(md) => Ok(md.is_dir()),
                Err(e) => Err(match e.kind() {
                    std::io::ErrorKind::NotFound => {
                        format!("Ferrule can't find \"{}\". Check the spelling and try again.", path.display())
                    }
                    std::io::ErrorKind::PermissionDenied => format!("Access to \"{}\" was denied.", path.display()),
                    _ => format!("Can't open \"{}\": {}", path.display(), e),
                }),
            };
            let _ = tx.send(Msg::TypedPath { generation, raw, path, result });
        });
        cx.notify();
    }

    fn finish_typed_path(&mut self, _raw: String, path: PathBuf, result: Result<bool, String>, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(true) => {
                self.navigate(Location::Dir(path), window, cx);
                window.focus(&self.list_focus, cx);
            }
            Ok(false) => {
                self.editing_path = false;
                self.launch(path.clone());
                if let Some(parent) = path.parent() {
                    self.navigate_with(Location::Dir(parent.to_path_buf()), Some(path.clone()), window, cx);
                }
                window.focus(&self.list_focus, cx);
            }
            Err(msg) => {
                self.notify_user(msg, true);
                cx.notify();
            }
        }
    }

    fn on_path_input_event(&mut self, state: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => {
                let text = match self.completion_ix.and_then(|i| self.completions.get(i)) {
                    Some(c) => c.clone(),
                    None => state.read(cx).value().to_string(),
                };
                self.go_to_typed_path(&text, window, cx);
            }
            InputEvent::Change => {
                if !self.suppress_path_change {
                    self.update_completions(cx);
                    cx.notify();
                }
            }
            InputEvent::Blur => {
                self.editing_path = false;
                self.completions.clear();
                cx.notify();
            }
            _ => {}
        }
    }

    // ---- filter & search ----------------------------------------------------------------------

    fn set_filter_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_filter_change = true;
        let text = text.to_string();
        self.filter_input.update(cx, |s, cx| s.set_value(text, window, cx));
        self.suppress_filter_change = false;
    }

    pub fn focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab().location == Location::Settings && !self.editing_path {
            return;
        }
        self.filter_input.update(cx, |s, cx| {
            s.select_all(window, cx);
            s.focus(window, cx);
        });
    }

    pub fn focus_list(&mut self, _: &FocusList, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        if self.tab().cursor.is_none() && !self.tab().entries.is_empty() {
            self.move_cursor(0, CursorMove::Select, cx);
        }
    }

    pub fn clear_filter(&mut self, _: &ClearFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.set_filter_text("", window, cx);
        self.tab_mut().set_filter(String::new());
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn on_filter_input_event(&mut self, state: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::Change if !self.suppress_filter_change => {
                let text = state.read(cx).value().to_string();
                let t = self.tab_mut();
                t.set_filter(text.clone());
                let n = t.entries.len();
                let scope = if matches!(t.location, Location::Search { .. }) { "these results" } else { "this folder" };
                self.announce(if text.is_empty() {
                    "Filter cleared".to_string()
                } else {
                    format!("{n} matching items in {scope}. Press Enter to search subfolders.")
                });
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                let query = state.read(cx).value().trim().to_string();
                let root = match &self.tab().location {
                    Location::Dir(p) => Some(p.clone()),
                    Location::Search { root, .. } => Some(root.clone()),
                    _ => None,
                };
                match root {
                    Some(root) if !query.is_empty() => {
                        self.navigate(Location::Search { root, query }, window, cx);
                        window.focus(&self.list_focus, cx);
                    }
                    None => self.notify_user("Open a folder first to search inside it.", true),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // ---- rename & new folder ------------------------------------------------------------------

    pub fn start_rename(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.tab().entries.iter().find(|e| e.path == path).cloned() else { return };
        if !entry.is_real() || path.parent().is_none() {
            self.notify_user("This item can't be renamed here.", true);
            return;
        }
        let range = fs::stem_range(&entry.name, entry.is_dir);
        self.renaming = Some(Renaming { path: path.clone(), error: None });
        self.rename_input.update(cx, |s, cx| {
            s.set_value(entry.name.clone(), window, cx);
            s.set_selected_range(range, cx);
            s.focus(window, cx);
        });
        if let Some(ix) = self.tab().index_of(&path) {
            self.tab().scroll.scroll_to_item(ix / self.tab().cols.max(1), ScrollStrategy::Nearest);
        }
        self.announce(format!("Renaming {}. Type a new name and press Enter, or Escape to cancel.", entry.name));
        cx.notify();
    }

    pub fn rename_selected(&mut self, _: &Rename, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let target = self
            .tab()
            .cursor
            .clone()
            .filter(|c| self.tab().selected.contains(c))
            .or_else(|| self.selected_paths().into_iter().next());
        if let Some(p) = target {
            self.start_rename(p, window, cx);
        }
    }

    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(r) = self.renaming.clone() else { return true };
        let new_name = self.rename_input.read(cx).value().to_string();
        let old_name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if new_name == old_name {
            self.renaming = None;
            window.focus(&self.list_focus, cx);
            cx.notify();
            return true;
        }
        match ops::rename(&r.path, &new_name) {
            Ok(new_path) => {
                self.renaming = None;
                self.undo_stack.push(UndoStep::Rename { from: r.path.clone(), to: new_path.clone() });
                let t = self.tab_mut();
                t.selected.clear();
                t.selected.insert(new_path.clone());
                t.cursor = Some(new_path.clone());
                t.anchor = Some(new_path.clone());
                t.pending_view = Some(ViewState { selected: vec![new_path.clone()], cursor: Some(new_path), scroll: None });
                let ix = self.active;
                self.reload_tab(ix, true, cx);
                self.announce(format!("Renamed to {new_name}"));
                window.focus(&self.list_focus, cx);
                true
            }
            Err(e) => {
                self.renaming = Some(Renaming { error: Some(e.clone()), ..r });
                self.announce(e);
                cx.notify();
                false
            }
        }
    }

    pub fn cancel_rename(&mut self, _: &CancelRename, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        window.focus(&self.list_focus, cx);
        self.announce("Rename cancelled");
        cx.notify();
    }

    fn on_rename_input_event(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => {
                self.swallow_enter_until = Some(Instant::now() + Duration::from_millis(300));
                self.commit_rename(window, cx);
            }
            InputEvent::Change => {
                let v = self.rename_input.read(cx).value().to_string();
                if let Some(r) = &mut self.renaming {
                    r.error = fs::validate_name(&v).err();
                    cx.notify();
                }
            }
            InputEvent::Blur => {
                if self.renaming.is_some() && !self.commit_rename(window, cx) {
                    let err = self.renaming.take().and_then(|r| r.error).unwrap_or_default();
                    self.notify_user(format!("Rename cancelled: {err}"), true);
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    pub fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui_blocked() {
            return;
        }
        let Some(dir) = self.tab().location.dir().map(Path::to_path_buf) else {
            self.notify_user("New folders can only be created inside a folder.", true);
            return;
        };
        match ops::create_folder(&dir, &fs::new_folder_name(&dir)) {
            Ok(path) => {
                self.undo_stack.push(UndoStep::NewFolder { path: path.clone() });
                if let Ok(md) = std::fs::metadata(&path) {
                    let entry = Arc::new(fs::entry_from(path.clone(), md));
                    let t = self.tab_mut();
                    t.all.push(entry.clone());
                    t.entries.push(entry);
                    t.selected.clear();
                    t.selected.insert(path.clone());
                    t.cursor = Some(path.clone());
                }
                self.start_rename(path, window, cx);
            }
            Err(e) => self.notify_user(format!("Couldn't create a folder: {e}"), true),
        }
        cx.notify();
    }

    // ---- clipboard ----------------------------------------------------------------------------

    fn clip(&mut self, cut: bool, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .into_iter()
            .filter(|e| e.is_real())
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        match win::set_clipboard_files(&paths, cut) {
            Ok(()) => {
                self.cut_paths = if cut { paths.iter().cloned().collect() } else { HashSet::new() };
                let n = paths.len();
                self.announce(format!(
                    "{} {n} item{} to the clipboard",
                    if cut { "Cut" } else { "Copied" },
                    if n == 1 { "" } else { "s" }
                ));
            }
            Err(e) => self.notify_user(e, true),
        }
        cx.notify();
    }

    pub fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        self.clip(false, cx);
    }

    pub fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        self.clip(true, cx);
    }

    pub fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if self.ui_blocked() {
            return;
        }
        match self.tab().location.dir().map(Path::to_path_buf) {
            Some(dir) => self.paste_into(dir, cx),
            None => self.notify_user("Open a folder to paste into.", true),
        }
    }

    pub fn paste_into(&mut self, dest: PathBuf, cx: &mut Context<Self>) {
        let Some((paths, cut)) = win::clipboard_files() else {
            self.notify_user("There are no files on the clipboard.", false);
            cx.notify();
            return;
        };
        let seq = cut.then(win::clipboard_sequence);
        self.start_op_ex(if cut { Kind::Move } else { Kind::Copy }, paths, Some(dest), seq, true, cx);
    }

    pub fn copy_path(&mut self, _: &CopyPath, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            if let Some(d) = self.tab().location.dir() {
                paths.push(d.to_path_buf());
            }
        }
        if paths.is_empty() {
            return;
        }
        let text = paths.iter().map(|p| format!("\"{}\"", p.display())).collect::<Vec<_>>().join("\r\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.announce(format!("Copied {} path{}", paths.len(), if paths.len() == 1 { "" } else { "s" }));
        cx.notify();
    }

    // ---- delete -------------------------------------------------------------------------------

    fn deletable(&self) -> Vec<PathBuf> {
        self.selected_entries()
            .into_iter()
            .filter(|e| e.is_real() && e.path.parent().is_some())
            .map(|e| e.path.clone())
            .collect()
    }

    pub fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let paths = self.deletable();
        if paths.is_empty() {
            return;
        }
        let (recyclable, not): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| win::recycle_supported(p));
        if !not.is_empty() {
            let n = not.len();
            let message = format!(
                "{} on a drive or network location without a Recycle Bin, so {} can't be recovered after deleting.{}\n\nDelete {} permanently?",
                if n == 1 { "This item is".to_string() } else { format!("{n} of these items are") },
                if n == 1 { "it" } else { "they" },
                if recyclable.is_empty() {
                    String::new()
                } else {
                    format!(" The other {} will go to the Recycle Bin.", recyclable.len())
                },
                if n == 1 { "it" } else { "them" },
            );
            let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
                if !recyclable.is_empty() {
                    this.start_op(Kind::Recycle, recyclable.clone(), None, cx);
                }
                this.start_op(Kind::DeletePermanently, not.clone(), None, cx);
            });
            self.open_modal(
                Modal::Confirm {
                    title: "No Recycle Bin here".into(),
                    message,
                    confirm: "Delete permanently".into(),
                    danger: true,
                    on_confirm,
                },
                window,
                cx,
            );
        } else {
            self.start_op(Kind::Recycle, recyclable, None, cx);
        }
    }

    pub fn delete_permanently(&mut self, _: &DeletePermanently, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let paths = self.deletable();
        if paths.is_empty() {
            return;
        }
        let n = paths.len();
        let what = if n == 1 {
            format!("\"{}\"", paths[0].file_name().map(|s| s.to_string_lossy()).unwrap_or_default())
        } else {
            format!("these {n} items")
        };
        let message = format!(
            "Permanently delete {what}? {} won't go to the Recycle Bin and can't be restored.",
            if n == 1 { "It" } else { "They" }
        );
        let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            this.start_op(Kind::DeletePermanently, paths.clone(), None, cx);
        });
        self.open_modal(
            Modal::Confirm { title: "Delete permanently?".into(), message, confirm: "Delete permanently".into(), danger: true, on_confirm },
            window,
            cx,
        );
    }

    // ---- operations ---------------------------------------------------------------------------

    pub fn start_op(&mut self, kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, cx: &mut Context<Self>) {
        self.start_op_ex(kind, sources, dest, None, true, cx);
    }

    fn start_op_ex(
        &mut self,
        kind: Kind,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
        clip_seq: Option<u32>,
        record_undo: bool,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        let op = ops::start(kind, sources, dest);
        self.announce(format!("{}…", op.label()));
        let status = op.snapshot();
        self.ops.push(OpEntry { op, status, finished_at: None, summary: None, clip_seq, record_undo, announced: 0, started: std::time::SystemTime::now() });
        cx.notify();
    }

    pub fn cancel_op(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.ops.iter().find(|e| e.op.id == id) {
            e.op.cancel();
        }
        if matches!(&self.modal, Some(Modal::Conflict { op_id, .. }) if *op_id == id) {
            self.modal = None;
        }
        self.announce("Cancelling…");
        cx.notify();
    }

    pub fn dismiss_op(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ops.retain(|e| e.op.id != id || e.finished_at.is_none());
        cx.notify();
    }

    pub fn answer_conflict(&mut self, resolution: Resolution, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Modal::Conflict { op_id, apply_all, .. }) = self.modal.take() {
            if let Some(e) = self.ops.iter_mut().find(|e| e.op.id == op_id) {
                e.op.answer(resolution, apply_all);
                // Don't re-open the dialog for the conflict we just answered.
                e.status.conflict = None;
            }
        }
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn on_op_finished(&mut self, i: usize, cx: &mut Context<Self>) {
        let (kind, dest, sources, status, clip_seq, record_undo, started) = {
            let e = &self.ops[i];
            (e.op.kind, e.op.dest.clone(), e.op.sources.clone(), e.status.clone(), e.clip_seq, e.record_undo, e.started)
        };
        let done = status.count(|o| *o == Outcome::Done);
        let failed = status.count(|o| matches!(o, Outcome::Failed(_) | Outcome::Partial(_)));
        let skipped = status.count(|o| matches!(o, Outcome::Skipped(_)));
        let cancelled = status.count(|o| *o == Outcome::Cancelled);
        let total = status.results.len();
        let items = |n: usize| format!("{n} item{}", if n == 1 { "" } else { "s" });
        let counted = if done == total { items(total) } else { format!("{done} of {}", items(total)) };
        let mut text = if kind == Kind::Recycle {
            format!("Moved {counted} to the Recycle Bin")
        } else {
            format!("{} {counted}", kind.past())
        };
        if let Some(d) = &dest {
            let name = d.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| d.display().to_string());
            text.push_str(&format!(" to {name}"));
        }
        text.push('.');
        if failed > 0 {
            text.push_str(&format!(" {failed} failed."));
        }
        if skipped > 0 {
            text.push_str(&format!(" {skipped} skipped."));
        }
        if cancelled > 0 {
            text.push_str(&format!(" {cancelled} cancelled."));
        }
        let problems = failed + skipped + cancelled > 0;
        self.ops[i].summary = Some((text.clone(), problems));
        self.announce(text.clone());

        // A pasted cut: if nobody changed the clipboard meanwhile, drop the entries that
        // moved and keep the ones that didn't (skipped / failed / cancelled).
        if let (Kind::Move, Some(seq)) = (kind, clip_seq) {
            if win::clipboard_sequence() == seq {
                let remaining: Vec<PathBuf> = status
                    .results
                    .iter()
                    .filter(|r| r.outcome != Outcome::Done && r.source.symlink_metadata().is_ok())
                    .map(|r| r.source.clone())
                    .collect();
                if remaining.is_empty() {
                    win::clear_clipboard();
                } else {
                    let _ = win::set_clipboard_files(&remaining, true);
                }
                self.cut_paths = remaining.into_iter().collect();
            }
        }

        // History and undo.
        self.history.insert(
            0,
            HistoryRecord {
                title: text.clone(),
                when: chrono::Local::now().format("%m/%d/%Y %I:%M:%S %p").to_string(),
                kind,
                dest: dest.clone(),
                results: status.results.clone(),
                details: status.details.clone(),
            },
        );
        self.history.truncate(50);
        // Merge with what other windows saved, then persist.
        let mut saved = load_history();
        saved.retain(|r| !self.history.iter().any(|h| h.title == r.title && h.when == r.when));
        self.history.extend(saved);
        self.history.truncate(50);
        save_history(&self.history);
        if record_undo && kind == Kind::Recycle {
            let originals: Vec<PathBuf> = status.results.iter().filter(|r| r.outcome == Outcome::Done).map(|r| r.source.clone()).collect();
            if !originals.is_empty() {
                // A little slack: Windows stamps the deletion time itself.
                let since = started - Duration::from_secs(2);
                self.undo_stack.push(UndoStep::Recycle { originals, since });
            }
        }
        if kind == Kind::Recycle || kind == Kind::DeletePermanently {
            for ix in 0..self.tabs.len() {
                if self.tabs[ix].location == Location::RecycleBin {
                    self.reload_tab(ix, true, cx);
                }
            }
        }
        if record_undo && matches!(kind, Kind::Copy | Kind::Move) && !status.effects.is_empty() {
            self.undo_stack.push(UndoStep::Transfer { kind, effects: status.effects.clone() });
            if self.undo_stack.len() > 50 {
                self.undo_stack.remove(0);
            }
        }

        // Select what landed in the destination, like Explorer.
        let targets: Vec<PathBuf> =
            status.results.iter().filter(|r| r.outcome == Outcome::Done).filter_map(|r| r.target.clone()).collect();
        let mut affected: Vec<PathBuf> = sources.iter().filter_map(|s| s.parent().map(Path::to_path_buf)).collect();
        // Undo moves items to their original folders.
        affected.extend(status.results.iter().filter_map(|r| r.target.as_ref()?.parent().map(Path::to_path_buf)));
        if let Some(d) = &dest {
            affected.push(d.clone());
        }
        for ix in 0..self.tabs.len() {
            let Some(dir) = self.tabs[ix].location.dir().map(Path::to_path_buf) else {
                if matches!(self.tabs[ix].location, Location::Search { .. }) && kind != Kind::Copy {
                    // Drop vanished search results without re-running the search.
                    let t = &mut self.tabs[ix];
                    t.all.retain(|e| e.path.symlink_metadata().is_ok());
                    t.refilter();
                }
                continue;
            };
            if affected.iter().any(|a| fs::same_path(a, &dir)) {
                if dest.as_deref().is_some_and(|d| fs::same_path(d, &dir)) && !targets.is_empty() {
                    self.tabs[ix].pending_view =
                        Some(ViewState { selected: targets.clone(), cursor: targets.first().cloned(), scroll: None });
                }
                self.reload_tab(ix, true, cx);
            }
        }
        cx.notify();
    }

    pub fn show_results(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.ops.iter().find(|e| e.op.id == id) {
            let title = e.summary.as_ref().map(|s| s.0.clone()).unwrap_or_else(|| e.op.label());
            let mut results = e.status.results.clone();
            // Problems inside folders, listed after the top-level items.
            results.extend(e.status.details.iter().cloned());
            self.open_modal(Modal::Results { title, results }, window, cx);
        }
    }

    // ---- undo, retry, history ------------------------------------------------------------------

    pub fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let Some(step) = self.undo_stack.pop() else {
            self.notify_user("Nothing to undo.", false);
            cx.notify();
            return;
        };
        let what = step.describe();
        match step {
            UndoStep::Rename { from, to } => {
                let name = from.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                match ops::rename(&to, &name) {
                    Ok(p) => {
                        if let Some(ix) = self.tabs.iter().position(|t| t.location.dir().is_some_and(|d| p.parent() == Some(d))) {
                            self.tabs[ix].pending_view = Some(ViewState { selected: vec![p.clone()], cursor: Some(p), scroll: None });
                            self.reload_tab(ix, true, cx);
                        }
                        self.announce(format!("Undid {what}"));
                    }
                    Err(e) => self.notify_user(format!("Couldn't undo the {what}: {e}"), true),
                }
            }
            UndoStep::NewFolder { path } => match std::fs::remove_dir(&path) {
                Ok(()) => self.announce(format!("Undid {what}")),
                Err(_) => self.notify_user(format!("Couldn't undo the {what}: it isn't empty or no longer exists."), true),
            },
            UndoStep::NewFile { path, stamp } => {
                let unchanged = path.symlink_metadata().map(|m| m.len() == 0).unwrap_or(false) && ops::stamp(&path, true) == stamp;
                if !unchanged {
                    self.notify_user(format!("Couldn't undo the {what}: the file was changed or is gone, so it was left alone."), true);
                } else {
                    match std::fs::remove_file(&path) {
                        Ok(()) => self.announce(format!("Undid {what}")),
                        Err(e) => self.notify_user(format!("Couldn't undo the {what}: {e}"), true),
                    }
                }
            }
            UndoStep::Recycle { originals, since } => {
                self.announce(format!("Undoing the {what}: restoring from the Recycle Bin"));
                self.restore_paths(originals, since);
            }
            UndoStep::Transfer { effects, .. } => {
                let reversible = effects.iter().filter(|e| e.reversible()).count();
                if reversible == 0 {
                    // Still run it so every item gets an explicit reason in Details.
                    self.notify_user(format!("The {what} can't be undone automatically — see Details for why."), true);
                } else {
                    self.announce(format!("Undoing the {what}"));
                }
                let op = ops::start_undo(effects);
                let status = op.snapshot();
                self.ops.push(OpEntry { op, status, finished_at: None, summary: None, clip_seq: None, record_undo: false, announced: 0, started: std::time::SystemTime::now() });
            }
        }
        cx.notify();
    }

    pub fn retry(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rec) = self.history.get(index) else { return };
        let items = rec.retryable();
        let (kind, dest) = (rec.kind, rec.dest.clone());
        if items.is_empty() {
            self.notify_user("Nothing left to retry.", false);
            return;
        }
        self.close_modal(window, cx);
        self.start_op(kind, items, dest, cx);
    }

    pub fn show_history(&mut self, _: &ShowHistory, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::History, window, cx);
    }

    pub fn show_history_details(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rec) = self.history.get(index) {
            let mut results = rec.results.clone();
            results.extend(rec.details.iter().cloned());
            let title = rec.title.clone();
            self.modal = None;
            self.open_modal(Modal::Results { title, results }, window, cx);
        }
    }

    // ---- drag & drop --------------------------------------------------------------------------

    /// Decides copy vs move for a drop like Explorer: Ctrl copies, Shift moves, otherwise
    /// same drive moves and different drives copy.
    pub fn drop_kind(sources: &[PathBuf], dest: &Path, external: bool) -> Result<Kind, String> {
        if sources.is_empty() {
            return Err("Nothing to drop".into());
        }
        if sources.iter().any(|s| fs::same_path(s, dest) || (s.is_dir() && fs::is_within(dest, s))) {
            return Err("Can't put a folder inside itself".into());
        }
        let (ctrl, shift) = win::modifier_keys();
        let same_volume = sources.iter().all(|s| fs::volume_root(s) == fs::volume_root(dest));
        // Drops from other apps default to Copy: GPUI always reports "Copy" to the source's
        // drag cursor, so this keeps the shell's cursor badge and Ferrule's hint in agreement.
        // Drops from other apps always copy: GPUI reports "Copy" to the source's drag
        // cursor, so the shell badge, Ferrule's hint and the result always agree.
        let kind = if ctrl || external {
            Kind::Copy
        } else if shift || same_volume {
            Kind::Move
        } else {
            Kind::Copy
        };
        if kind == Kind::Move && sources.iter().all(|s| s.parent().is_some_and(|p| fs::same_path(p, dest))) {
            return Err("Already in this folder".into());
        }
        Ok(kind)
    }

    /// Called by drop targets while dragging over them, to preview what a drop would do.
    pub fn hover_drop(&mut self, sources: &[PathBuf], dest: &Path, position: Point<Pixels>, external: bool) {
        let (ctrl, shift) = win::modifier_keys();
        let keys = (ctrl, shift, external);
        let result = match &self.hint_cache {
            Some((p, k, r)) if p == dest && *k == keys => r.clone(),
            _ => {
                let r = Self::drop_kind(sources, dest, external);
                self.hint_cache = Some((dest.to_path_buf(), keys, r.clone()));
                r
            }
        };
        let name = dest.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| fs::drive_label(dest));
        let (text, ok) = match result {
            Ok(Kind::Copy) => (format!("Copy to {name}"), true),
            Ok(_) => (format!("Move to {name}"), true),
            Err(e) => (e, false),
        };
        self.hint_next = Some(DropHint { target: dest.to_path_buf(), text, ok, position });
    }

    /// Root-level drag-move handler: commits the hint chosen by targets this frame.
    pub fn commit_drop_hint(&mut self, cx: &mut Context<Self>) {
        let next = self.hint_next.take();
        if next != self.drop_hint {
            if let Some(h) = &next {
                if self.drop_hint.as_ref().is_none_or(|d| d.text != h.text) {
                    self.announcement = h.text.clone();
                }
            }
            self.drop_hint = next;
            cx.notify();
        }
    }

    pub fn drop_on(&mut self, sources: Vec<PathBuf>, dest: PathBuf, external: bool, cx: &mut Context<Self>) {
        if std::env::var_os("FERRULE_DEBUG").is_some() {
            eprintln!("drop {sources:?} -> {dest:?} external={external}");
        }
        self.drop_hint = None;
        // Do exactly what the hint showed for this target, even if a modifier key was
        // released at the same instant as the mouse button.
        let shown = match self.hint_cache.take() {
            Some((p, _, r)) if p == dest => Some(r),
            _ => None,
        };
        match shown.unwrap_or_else(|| Self::drop_kind(&sources, &dest, external)) {
            Ok(kind) => self.start_op(kind, sources, Some(dest), cx),
            Err(e) => {
                self.announce(e);
                cx.notify();
            }
        }
    }

    pub fn drag_out(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_active_drag(window);
        self.drop_hint = None;
        let tx = self.tx.clone();
        win::start_drag_out(paths, move || {
            let _ = tx.send(Msg::DragOutDone);
        });
        cx.notify();
    }

    // ---- menus ----------------------------------------------------------------------------------

    pub fn open_menu(&mut self, label: &str, position: Point<Pixels>, items: Vec<MenuItem>, window: &mut Window, cx: &mut Context<Self>) {
        let highlighted = items.iter().position(MenuItem::is_enabled);
        self.menu = Some(Menu { label: label.into(), position, items, highlighted });
        window.focus(&self.menu_focus, cx);
        self.announce(format!("{label} menu"));
        cx.notify();
    }

    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            window.focus(&self.list_focus, cx);
            cx.notify();
        }
    }

    pub fn menu_close(&mut self, _: &MenuClose, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
    }

    fn menu_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else { return };
        let n = menu.items.len();
        if n == 0 {
            return;
        }
        let mut i = menu.highlighted.unwrap_or(if forward { n - 1 } else { 0 });
        for _ in 0..n {
            i = if forward { (i + 1) % n } else { (i + n - 1) % n };
            if menu.items[i].is_enabled() {
                menu.highlighted = Some(i);
                if let MenuItem::Action { label, .. } = &menu.items[i] {
                    self.announcement = label.clone();
                }
                break;
            }
        }
        cx.notify();
    }

    pub fn menu_next(&mut self, _: &MenuNext, _: &mut Window, cx: &mut Context<Self>) {
        self.menu_step(true, cx);
    }

    pub fn menu_prev(&mut self, _: &MenuPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.menu_step(false, cx);
    }

    pub fn menu_activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let handler = match self.menu.as_ref().and_then(|m| m.items.get(ix)) {
            Some(MenuItem::Action { enabled: true, handler, .. }) => handler.clone(),
            _ => return,
        };
        self.close_menu(window, cx);
        handler(self, window, cx);
        cx.notify();
    }

    pub fn menu_confirm(&mut self, _: &MenuConfirm, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.menu.as_ref().and_then(|m| m.highlighted) {
            self.menu_activate(ix, window, cx);
        }
    }

    pub fn item_menu(&self, cx: &App) -> Vec<MenuItem> {
        let entries = self.selected_entries();
        if self.tab().location == Location::RecycleBin {
            let any = !entries.is_empty();
            return vec![
                item("Restore", |this: &mut Explorer, _, _| this.restore_selected()).enabled(any),
                MenuItem::Separator,
                item("Delete permanently…", |this: &mut Explorer, w, cx| this.purge_selected(w, cx)).enabled(any).danger(),
                MenuItem::Separator,
                item("Open in Windows Recycle Bin", |_: &mut Explorer, _, _| win::open_recycle_bin()),
            ];
        }
        let single = (entries.len() == 1).then(|| entries[0].clone());
        let any_real = entries.iter().any(|e| e.is_real());
        let single_dir = single.clone().filter(|e| e.is_dir);
        let single_file = single.clone().filter(|e| !e.is_dir);
        let in_search = matches!(self.tab().location, Location::Search { .. });
        let clip = win::clipboard_has_files();
        let mut items = vec![item("Open", |this: &mut Explorer, w, cx| this.open_selected(&OpenSelected, w, cx)).key("Enter")];
        if single.as_ref().is_some_and(|e| e.is_real()) {
            items.push(item("Peek", |this: &mut Explorer, w, cx| this.open_peek(w, cx)).key("Space"));
        }
        if let Some(d) = single_dir.clone() {
            let p = d.path.clone();
            items.push(item("Open in new tab", move |this: &mut Explorer, w, cx| this.open_tab_at(Location::Dir(p.clone()), w, cx)));
            let p = d.path.clone();
            items.push(item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(p.clone()), None, cx)));
        }
        if let Some(f) = single_file {
            let p = f.path.clone();
            items.push(item("Open with…", move |this: &mut Explorer, _, _| this.open_with(p.clone())));
        }
        if let Some(d) = single.clone().filter(|e| e.is_dir && e.is_real()) {
            let p = d.path.clone();
            items.push(item("Open in Terminal", move |this: &mut Explorer, _, _| this.open_terminal(p.clone())));
        }
        if let Some(e) = single.clone().filter(|_| in_search) {
            let p = e.path.clone();
            items.push(item("Open file location", move |this: &mut Explorer, w, cx| this.open_containing_folder(p.clone(), w, cx)));
        }
        items.push(MenuItem::Separator);
        items.push(item("Cut", |this: &mut Explorer, w, cx| this.cut(&Cut, w, cx)).key("Ctrl+X").enabled(any_real));
        items.push(item("Copy", |this: &mut Explorer, w, cx| this.copy(&Copy, w, cx)).key("Ctrl+C").enabled(any_real));
        if let Some(d) = single_dir.clone() {
            let p = d.path.clone();
            items.push(item("Paste into folder", move |this: &mut Explorer, _, cx| this.paste_into(p.clone(), cx)).enabled(clip));
        }
        items.push(item("Copy as path", |this: &mut Explorer, w, cx| this.copy_path(&CopyPath, w, cx)).key("Ctrl+Shift+C"));
        if let Some(d) = single_dir {
            let p = d.path.clone();
            let pinned = cx.global::<Prefs>().is_pinned(&p);
            items.push(MenuItem::Separator);
            items.push(item(if pinned { "Unpin from sidebar" } else { "Pin to sidebar" }, move |this: &mut Explorer, _, cx| {
                this.toggle_pin(p.clone(), cx)
            }));
        }
        items.push(MenuItem::Separator);
        items.push(
            item("Rename", |this: &mut Explorer, w, cx| this.rename_selected(&Rename, w, cx))
                .key("F2")
                .enabled(single.is_some() && any_real),
        );
        items.push(item("Delete", |this: &mut Explorer, w, cx| this.delete(&Delete, w, cx)).key("Del").enabled(any_real));
        items.push(
            item("Delete permanently…", |this: &mut Explorer, w, cx| this.delete_permanently(&DeletePermanently, w, cx))
                .key("Shift+Del")
                .enabled(any_real)
                .danger(),
        );
        items.push(MenuItem::Separator);
        if let Some(e) = single {
            let p = e.path.clone();
            items.push(item("Show in Windows Explorer", move |_: &mut Explorer, _, _| win::reveal_in_explorer(&p)));
        }
        let pos = self.cursor_menu_position();
        items.push(
            item("Show more options (Windows menu)", move |this: &mut Explorer, w, cx| this.shell_menu_at(pos, true, w, cx))
                .key("Shift+Right-click")
                .enabled(any_real),
        );
        items.push(item("Properties", |this: &mut Explorer, w, cx| this.properties(&Properties, w, cx)).key("Alt+Enter"));
        items
    }

    pub fn background_menu(&self, cx: &App) -> Vec<MenuItem> {
        let dir = self.tab().location.dir().map(Path::to_path_buf);
        let has_dir = dir.is_some();
        if self.tab().location == Location::RecycleBin {
            return vec![
                item("Refresh", |this: &mut Explorer, w, cx| this.refresh(&Refresh, w, cx)).key("F5"),
                item("Select all", |this: &mut Explorer, w, cx| this.select_all(&SelectAll, w, cx)).key("Ctrl+A"),
                MenuItem::Separator,
                item("Open in Windows Recycle Bin", |_: &mut Explorer, _, _| win::open_recycle_bin()),
            ];
        }
        let clip = win::clipboard_has_files();
        let mut items = self.view_modes_menu(cx);
        items.push(MenuItem::Separator);
        items.extend(self.sort_menu(cx));
        items.push(MenuItem::Separator);
        items.extend(self.new_menu());
        items.push(MenuItem::Separator);
        items.push(item("Paste", |this: &mut Explorer, w, cx| this.paste(&Paste, w, cx)).key("Ctrl+V").enabled(has_dir && clip));
        items.push(item("Paste shortcut", |this: &mut Explorer, _, cx| this.paste_shortcut(cx)).enabled(has_dir && clip));
        items.push(item("Select all", |this: &mut Explorer, w, cx| this.select_all(&SelectAll, w, cx)).key("Ctrl+A"));
        items.push(item("Refresh", |this: &mut Explorer, w, cx| this.refresh(&Refresh, w, cx)).key("F5"));
        items.push(MenuItem::Separator);
        items.push(
            item("Copy folder path", |this: &mut Explorer, _, cx| {
                if let Some(d) = this.tab().location.dir() {
                    cx.write_to_clipboard(ClipboardItem::new_string(format!("\"{}\"", d.display())));
                    this.announce("Copied folder path");
                }
            })
            .enabled(has_dir),
        );
        if let Some(d) = dir {
            let p = d.clone();
            let pinned = cx.global::<Prefs>().is_pinned(&p);
            items.push(item(if pinned { "Unpin this folder" } else { "Pin this folder" }, move |this: &mut Explorer, _, cx| {
                this.toggle_pin(p.clone(), cx)
            }));
            let p = d.clone();
            items.push(item("Open in Terminal", move |this: &mut Explorer, _, _| this.open_terminal(p.clone())));
            let p = d.clone();
            items.push(item("Open in Windows Explorer", move |_: &mut Explorer, _, _| win::open_in_explorer(&p)));
            let pos = self.cursor_menu_position();
            items.push(item("Show more options (Windows menu)", move |this: &mut Explorer, w, cx| this.shell_menu_at(pos, false, w, cx)));
            let p = d.clone();
            items.push(item("Folder properties", move |this: &mut Explorer, w, cx| this.show_properties(vec![p.clone()], w, cx)));
        }
        items
    }

    pub fn sort_menu(&self, _cx: &App) -> Vec<MenuItem> {
        let p = self.tab();
        let mut items: Vec<MenuItem> = [
            ("Sort by name", SortKey::Name),
            ("Sort by date modified", SortKey::Modified),
            ("Sort by type", SortKey::Kind),
            ("Sort by size", SortKey::Size),
        ]
        .into_iter()
        .map(|(label, key)| item(label, move |this: &mut Explorer, _, cx| this.set_sort(key, cx)).checked(p.sort == key))
        .collect();
        if matches!(self.tab().location, Location::Search { .. } | Location::RecycleBin) {
            let label = if self.tab().location == Location::RecycleBin { "Sort by original location" } else { "Sort by folder" };
            items.push(item(label, |this: &mut Explorer, _, cx| this.set_sort(SortKey::Folder, cx)).checked(p.sort == SortKey::Folder));
        }
        items.push(MenuItem::Separator);
        let key = p.sort;
        items.push(item("Ascending", move |this: &mut Explorer, _, cx| this.set_sort_dir(key, true, cx)).checked(p.ascending));
        items.push(item("Descending", move |this: &mut Explorer, _, cx| this.set_sort_dir(key, false, cx)).checked(!p.ascending));
        items
    }

    /// Details / List / icon sizes for the current folder.
    pub fn view_modes_menu(&self, _cx: &App) -> Vec<MenuItem> {
        let current = self.tab().mode;
        let mut items: Vec<MenuItem> = ViewMode::ALL
            .iter()
            .rev()
            .map(|m| {
                let m = *m;
                item(m.label(), move |this: &mut Explorer, _, cx| this.set_view(m, cx)).key(m.shortcut()).checked(current == m)
            })
            .collect();
        items.push(item("Larger (Ctrl+wheel up)", |this: &mut Explorer, _, cx| this.view_step(true, cx)).key("Ctrl+="));
        items.push(item("Smaller (Ctrl+wheel down)", |this: &mut Explorer, _, cx| this.view_step(false, cx)).key("Ctrl+-"));
        items
    }

    pub fn new_menu(&self) -> Vec<MenuItem> {
        let has_dir = self.tab().location.dir().is_some();
        vec![
            item("New folder", |this: &mut Explorer, w, cx| this.new_folder(&NewFolder, w, cx)).key("Ctrl+Shift+N").enabled(has_dir),
            item("New text document", |this: &mut Explorer, w, cx| this.new_text_file(w, cx)).enabled(has_dir),
        ]
    }

    /// Column chooser (header right-click).
    pub fn columns_menu(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        vec![
            item("Name", |_: &mut Explorer, _, _| {}).checked(true).enabled(false),
            item(if self.tab().location == Location::RecycleBin { "Date deleted" } else { "Date modified" }, |this: &mut Explorer, _, cx| {
                this.update_prefs(cx, |p| p.show_col_date = !p.show_col_date)
            })
            .checked(p.show_col_date),
            item("Type", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.show_col_type = !p.show_col_type)).checked(p.show_col_type),
            item("Size", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.show_col_size = !p.show_col_size)).checked(p.show_col_size),
            MenuItem::Separator,
            item("Size all columns to fit", |this: &mut Explorer, _, cx| {
                for t in [ResizeTarget::Date, ResizeTarget::Type, ResizeTarget::Size, ResizeTarget::Folder] {
                    this.autofit_column(t, cx);
                }
            }),
        ]
    }

    /// Double-click on a column divider: width that fits the visible values.
    pub fn autofit_column(&mut self, target: ResizeTarget, cx: &mut Context<Self>) {
        let t = self.tab();
        let header = match target {
            ResizeTarget::Date => 13,
            ResizeTarget::Type => 4,
            ResizeTarget::Size => 4,
            ResizeTarget::Folder => 6,
            ResizeTarget::Sidebar => return,
        };
        let longest = t
            .entries
            .iter()
            .take(5000)
            .map(|e| match target {
                ResizeTarget::Date => e.modified_text().chars().count(),
                ResizeTarget::Type => e.kind.chars().count(),
                ResizeTarget::Size => e.size_text().chars().count(),
                _ => e.folder.as_deref().map(|f| f.chars().count()).unwrap_or(0),
            })
            .max()
            .unwrap_or(0)
            .max(header);
        // ~6.6 px per character at the list's text size, plus cell padding.
        let w = (longest as f32 * 6.6 + 26.).clamp(60., 600.);
        self.update_prefs(cx, |p| match target {
            ResizeTarget::Date => p.col_date = w,
            ResizeTarget::Type => p.col_type = w,
            ResizeTarget::Size => p.col_size = w,
            ResizeTarget::Folder => p.col_folder = w,
            ResizeTarget::Sidebar => {}
        });
    }

    /// Back / Forward history (right-click or the ⌄ next to them).
    pub fn history_menu(&self) -> Vec<MenuItem> {
        let t = self.tab();
        let mut items = Vec::new();
        for (i, h) in t.forward.iter().enumerate().rev() {
            let steps = t.forward.len() - i;
            items.push(item(h.location.title(), move |this: &mut Explorer, w, cx| this.jump_history(false, steps, w, cx)));
        }
        items.push(item(t.location.title(), |_: &mut Explorer, _, _| {}).checked(true));
        for (i, h) in t.back.iter().enumerate().rev().take(20) {
            let steps = t.back.len() - i;
            items.push(item(h.location.title(), move |this: &mut Explorer, w, cx| this.jump_history(true, steps, w, cx)));
        }
        items
    }

    /// Right-click on a tab.
    pub fn tab_menu(&self, ix: usize) -> Vec<MenuItem> {
        let n = self.tabs.len();
        vec![
            item("Duplicate tab", move |this: &mut Explorer, w, cx| this.duplicate_tab(ix, w, cx)).key("Ctrl+Shift+K"),
            item("New tab", |this: &mut Explorer, w, cx| this.new_tab(&NewTab, w, cx)).key("Ctrl+T"),
            MenuItem::Separator,
            item("Close tab", move |this: &mut Explorer, w, cx| this.close_tab_at(ix, w, cx)).key("Ctrl+W"),
            item("Close other tabs", move |this: &mut Explorer, w, cx| this.close_other_tabs(ix, false, w, cx)).enabled(n > 1),
            item("Close tabs to the right", move |this: &mut Explorer, w, cx| this.close_other_tabs(ix, true, w, cx)).enabled(ix + 1 < n),
            MenuItem::Separator,
            item("Reopen closed tab", |this: &mut Explorer, w, cx| this.reopen_closed_tab(&ReopenClosedTab, w, cx))
                .key("Ctrl+Shift+T")
                .enabled(!self.closed_tabs.is_empty()),
        ]
    }

    pub fn view_menu(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let mut items = self.view_modes_menu(cx);
        items.push(MenuItem::Separator);
        items.push(
            item("Preview pane", |this: &mut Explorer, w, cx| this.toggle_preview(&TogglePreview, w, cx)).key("Alt+P").checked(p.preview_pane),
        );
        items.push(
            item("Details pane", |this: &mut Explorer, w, cx| this.toggle_details_pane(&ToggleDetailsPane, w, cx))
                .key("Alt+Shift+P")
                .checked(p.details_pane),
        );
        items.push(MenuItem::Separator);
        items.extend(self.settings_items(cx));
        items
    }

    pub fn settings_items(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let current = self.tab().location.dir().map(Path::to_path_buf);
        let mut items = Vec::new();
        items.push(
            item("File name extensions", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.show_extensions = !p.show_extensions))
                .checked(p.show_extensions),
        );
        items.push(
            item("Item check boxes", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.show_checkboxes = !p.show_checkboxes))
                .checked(p.show_checkboxes),
        );
        items.push(
            item("Always show icons, never thumbnails", |this: &mut Explorer, _, cx| {
                this.update_prefs(cx, |p| p.show_thumbnails = !p.show_thumbnails)
            })
            .checked(!p.show_thumbnails),
        );
        items.push(
            item("Expand tree to current folder", |this: &mut Explorer, _, cx| {
                this.update_prefs(cx, |p| p.tree_follow = !p.tree_follow);
                this.reveal_in_tree(cx);
            })
            .checked(p.tree_follow),
        );
        items.push(MenuItem::Separator);
        items.push(
            item("Show hidden items", |this: &mut Explorer, w, cx| this.toggle_hidden(&ToggleHidden, w, cx))
                .key("Ctrl+H")
                .checked(p.show_hidden),
        );
        items.push(
            item("Show protected operating system files", |this: &mut Explorer, w, cx| this.toggle_protected(&ToggleProtected, w, cx))
                .checked(p.show_protected && p.show_hidden),
        );
        items.push(MenuItem::Separator);
        let startup = p.startup.clone();
        items.push(
            item("Restore tabs on startup", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.restore_tabs = !p.restore_tabs))
                .checked(p.restore_tabs),
        );
        items.push(item("Start in: Home", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.startup = Startup::Home)).checked(startup == Startup::Home));
        items.push(
            item("Start in: This PC", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.startup = Startup::ThisPc))
                .checked(startup == Startup::ThisPc),
        );
        items.push(
            item("Start in: Last location", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.startup = Startup::LastLocation))
                .checked(startup == Startup::LastLocation),
        );
        let is_this_folder = matches!((&startup, &current), (Startup::Folder(a), Some(b)) if fs::same_path(a, b));
        let enabled = current.is_some();
        let startup_folder_label = match (&startup, &self.tab().location) {
            (Startup::Folder(path), Location::Settings) => format!("Start in: {}", path.display()),
            _ => "Start in: This folder".to_string(),
        };
        items.push(
            item(startup_folder_label, move |this: &mut Explorer, _, cx| {
                if let Some(c) = current.clone() {
                    this.update_prefs(cx, |p| p.startup = Startup::Folder(c));
                }
            })
            .enabled(enabled)
            .checked(is_this_folder || (self.tab().location == Location::Settings && matches!(startup, Startup::Folder(_)))),
        );
        items.push(MenuItem::Separator);
        let nt = p.new_tab.clone();
        items.push(
            item("New tab opens: Current folder", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.new_tab = NewTabTarget::CurrentFolder))
                .checked(nt == NewTabTarget::CurrentFolder),
        );
        items.push(
            item("New tab opens: Home", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.new_tab = NewTabTarget::Home))
                .checked(nt == NewTabTarget::Home),
        );
        items.push(
            item("New tab opens: This PC", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.new_tab = NewTabTarget::ThisPc))
                .checked(nt == NewTabTarget::ThisPc),
        );
        let cur2 = self.tab().location.dir().map(Path::to_path_buf);
        let is_chosen = matches!((&nt, &cur2), (NewTabTarget::Folder(a), Some(b)) if fs::same_path_lexical(a, b));
        let chosen_label = match (&nt, &self.tab().location) {
            (NewTabTarget::Folder(f), Location::Settings) => format!("New tab opens: {}", f.display()),
            (NewTabTarget::Folder(f), _) => format!("New tab opens: {} (set to this folder)", f.display()),
            _ => "New tab opens: This folder".to_string(),
        };
        items.push(
            item(chosen_label, move |this: &mut Explorer, _, cx| {
                if let Some(c) = cur2.clone() {
                    this.update_prefs(cx, |p| p.new_tab = NewTabTarget::Folder(c));
                }
            })
            .enabled(enabled)
            .checked(is_chosen || matches!(nt, NewTabTarget::Folder(_))),
        );
        items.push(MenuItem::Separator);
        let theme = p.theme;
        for (label, t) in [("Theme: System", ThemePref::System), ("Theme: Light", ThemePref::Light), ("Theme: Dark", ThemePref::Dark)] {
            items.push(item(label, move |this: &mut Explorer, w, cx| this.set_theme(t, w, cx)).checked(theme == t));
        }
        items
    }

    pub fn set_theme(&mut self, t: ThemePref, window: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.theme = t);
        crate::apply_theme(t, Some(window), cx);
        self.announce(format!("Theme: {t:?}"));
    }

    pub fn pin_menu(&self, path: PathBuf, cx: &App) -> Vec<MenuItem> {
        let (a, b, c, d, e) = (path.clone(), path.clone(), path.clone(), path.clone(), path.clone());
        let pins = &cx.global::<Prefs>().pins;
        let i = pins.iter().position(|p| *p == path);
        let n = pins.len();
        let mut items = vec![
            item("Open", move |this: &mut Explorer, w, cx| this.navigate(Location::Dir(a.clone()), w, cx)),
            item("Open in new tab", move |this: &mut Explorer, w, cx| this.open_tab_at(Location::Dir(b.clone()), w, cx)).key("Middle-click"),
            item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(c.clone()), None, cx)),
            MenuItem::Separator,
        ];
        if let Some(i) = i {
            items.push(item("Move up", move |this: &mut Explorer, _, cx| this.move_pin(i, i.saturating_sub(1), cx)).key("Alt+Shift+Up").enabled(i > 0));
            items.push(item("Move down", move |this: &mut Explorer, _, cx| this.move_pin(i, i + 1, cx)).key("Alt+Shift+Down").enabled(i + 1 < n));
            items.push(MenuItem::Separator);
        }
        items.push(item("Properties", move |this: &mut Explorer, w, cx| this.show_properties(vec![e.clone()], w, cx)));
        items.push(item("Unpin from sidebar", move |this: &mut Explorer, _, cx| this.toggle_pin(d.clone(), cx)));
        items
    }

    pub fn tabs_menu(&self) -> Vec<MenuItem> {
        let mut items: Vec<MenuItem> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| item(t.location.title(), move |this: &mut Explorer, w, cx| this.activate_tab(i, w, cx)).checked(i == self.active))
            .collect();
        items.push(MenuItem::Separator);
        items.push(
            item("Reopen closed tab", |this: &mut Explorer, w, cx| this.reopen_closed_tab(&ReopenClosedTab, w, cx))
                .key("Ctrl+Shift+T")
                .enabled(!self.closed_tabs.is_empty()),
        );
        items
    }

    pub fn crumbs_menu(&self) -> Vec<MenuItem> {
        let mut locs = vec![self.tab().location.clone()];
        while let Some(p) = locs.last().and_then(|l| l.parent()) {
            locs.push(p);
        }
        locs.into_iter()
            .map(|l| {
                let label = match &l {
                    Location::Dir(p) => p.display().to_string(),
                    other => other.title(),
                };
                item(label, move |this: &mut Explorer, w, cx| this.navigate(l.clone(), w, cx))
            })
            .collect()
    }

    pub fn context_menu_key(&mut self, _: &ContextMenu, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.cursor_menu_position();
        let items = if self.tab().selected.is_empty() { self.background_menu(cx) } else { self.item_menu(cx) };
        self.open_menu("Context", pos, items, window, cx);
    }

    pub fn toggle_pin(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let pinned = self.prefs(cx).is_pinned(&path);
        self.update_prefs(cx, |p| {
            if pinned {
                p.pins.retain(|x| !fs::same_path(x, &path));
            } else {
                p.pins.push(path.clone());
            }
        });
        let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        self.announce(if pinned { format!("Unpinned {name}") } else { format!("Pinned {name}") });
    }

    // ---- dialogs -----------------------------------------------------------------------------------

    pub fn open_modal(&mut self, modal: Modal, window: &mut Window, cx: &mut Context<Self>) {
        let label = match &modal {
            Modal::Confirm { title, message, .. } => format!("{title} {message}"),
            Modal::Conflict { .. } => "Replace or skip files".into(),
            Modal::Properties(p) => format!("Properties: {}", p.title),
            Modal::History => format!("Operation history, {} entries", self.history.len()),
            Modal::Results { title, .. } => title.clone(),
        };
        self.menu = None;
        self.modal = Some(modal);
        self.announce(label);
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.modal.take() {
            Some(Modal::Conflict { op_id, .. }) => self.cancel_op(op_id, cx),
            Some(Modal::Properties(info)) => info.cancel.store(true, Ordering::Relaxed),
            _ => {}
        }
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    pub fn dialog_cancel(&mut self, _: &DialogCancel, window: &mut Window, cx: &mut Context<Self>) {
        self.close_modal(window, cx);
    }

    pub fn confirm_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Modal::Confirm { on_confirm, .. }) = self.modal.take() {
            window.focus(&self.list_focus, cx);
            on_confirm(self, window, cx);
        }
        cx.notify();
    }

    pub fn properties(&mut self, _: &Properties, window: &mut Window, cx: &mut Context<Self>) {
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            if let Some(d) = self.tab().location.dir() {
                paths.push(d.to_path_buf());
            }
        }
        if !paths.is_empty() {
            self.show_properties(paths, window, cx);
        }
    }

    pub fn show_properties(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.next_props_key;
        self.next_props_key += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut rows: Vec<(String, String)> = Vec::new();
        let mut needs_stats = false;
        let (title, icon);
        if let [path] = paths.as_slice() {
            let drive = self.drives.iter().find(|d| d.root == *path).cloned();
            let entry = self.tab().entries.iter().find(|e| e.path == *path).cloned();
            title = entry
                .as_ref()
                .map(|e| e.name.clone())
                .or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| path.display().to_string());
            icon = entry.as_deref().map(fs::icon_for).unwrap_or("icons/folder.svg");
            if let Some(d) = drive {
                rows.push(("Type".into(), d.kind.describe().into()));
                rows.push(("Label".into(), if d.label.is_empty() { "(none)".into() } else { d.label.clone() }));
                rows.push(("Path".into(), path.display().to_string()));
                if let Some(r) = &d.remote {
                    rows.push(("Network path".into(), r.clone()));
                }
                rows.push(("Status".into(), if d.connected { "Connected".into() } else { "Disconnected / not ready".into() }));
                if let (Some(t), Some(f)) = (d.total, d.free) {
                    rows.push(("Capacity".into(), format!("{} ({} bytes)", fs::format_size(t), t)));
                    rows.push(("Used".into(), fs::format_size(t.saturating_sub(f))));
                    rows.push(("Free".into(), fs::format_size(f)));
                }
            } else {
                match std::fs::metadata(path) {
                    Ok(md) => {
                        let is_dir = md.is_dir();
                        rows.push(("Type".into(), fs::kind_for(&title, is_dir)));
                        rows.push(("Location".into(), path.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                        rows.push(("Full path".into(), path.display().to_string()));
                        if is_dir {
                            needs_stats = true;
                        } else {
                            rows.push(("Size".into(), format!("{} ({} bytes)", fs::format_size(md.len()), md.len())));
                        }
                        let t = |r: std::io::Result<std::time::SystemTime>| r.map(fs::format_time).unwrap_or_else(|_| "—".into());
                        rows.push(("Created".into(), t(md.created())));
                        rows.push(("Modified".into(), t(md.modified())));
                        rows.push(("Accessed".into(), t(md.accessed())));
                        let a = fs::attributes(&std::fs::symlink_metadata(path).unwrap_or(md));
                        let attrs: Vec<&str> = [
                            (fs::ATTR_READONLY, "Read-only"),
                            (fs::ATTR_HIDDEN, "Hidden"),
                            (fs::ATTR_SYSTEM, "System"),
                            (fs::ATTR_ARCHIVE, "Archive"),
                            (fs::ATTR_REPARSE, "Link / junction"),
                        ]
                        .into_iter()
                        .filter(|(bit, _)| a & bit != 0)
                        .map(|(_, name)| name)
                        .collect();
                        rows.push(("Attributes".into(), if attrs.is_empty() { "None".into() } else { attrs.join(", ") }));
                    }
                    Err(e) => rows.push(("Error".into(), e.to_string())),
                }
            }
        } else {
            title = format!("{} items", paths.len());
            icon = "icons/copy.svg";
            let parent = paths[0].parent().map(|p| p.display().to_string()).unwrap_or_default();
            rows.push(("Location".into(), parent));
            needs_stats = true;
        }
        if needs_stats {
            let (tx, c, ps) = (self.tx.clone(), cancel.clone(), paths.clone());
            std::thread::spawn(move || {
                let mut total = DirStats::default();
                for p in &ps {
                    let s = fs::tree_stats(p, &c);
                    total.bytes += s.bytes;
                    total.files += s.files;
                    total.dirs += s.dirs;
                    total.skipped += s.skipped;
                }
                if !c.load(Ordering::Relaxed) {
                    let _ = tx.send(Msg::PropsStats { key, stats: total });
                }
            });
        }
        self.open_modal(Modal::Properties(PropsInfo { key, title, icon, rows, paths, stats: None, needs_stats, cancel }), window, cx);
    }

    pub fn windows_properties(&mut self, path: PathBuf) {
        if let Err(e) = win::show_properties(&path) {
            self.notify_user(e, true);
        }
    }

    // ---- resizing --------------------------------------------------------------------------------

    pub fn start_resize(&mut self, target: ResizeTarget, x: Pixels, cx: &mut Context<Self>) {
        let p = self.prefs(cx);
        let start_value = match target {
            ResizeTarget::Sidebar => p.sidebar_width,
            ResizeTarget::Date => p.col_date,
            ResizeTarget::Type => p.col_type,
            ResizeTarget::Size => p.col_size,
            ResizeTarget::Folder => p.col_folder,
        };
        self.resizing = Some(Resize { target, start_x: x, start_value });
    }

    pub fn drag_resize(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(r) = &self.resizing else { return };
        let dx = f32::from(x - r.start_x);
        let target = r.target;
        let v = match target {
            ResizeTarget::Sidebar => (r.start_value + dx).clamp(150., 480.),
            _ => (r.start_value - dx).clamp(60., 600.),
        };
        cx.update_global::<Prefs, _>(|p, _| match target {
            ResizeTarget::Sidebar => p.sidebar_width = v,
            ResizeTarget::Date => p.col_date = v,
            ResizeTarget::Type => p.col_type = v,
            ResizeTarget::Size => p.col_size = v,
            ResizeTarget::Folder => p.col_folder = v,
        });
        cx.notify();
    }

    pub fn end_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing.take().is_some() {
            cx.global::<Prefs>().save();
        }
    }
}

fn describe_open_error(dir: &Path, e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(21) => format!("The drive \"{}\" isn't ready. Insert a disk or reconnect it.", fs::drive_label(dir)),
        Some(53) | Some(67) | Some(1222) => format!("The network location \"{}\" can't be reached.", dir.display()),
        _ => match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("\"{}\" is no longer available. It may have been moved, deleted or disconnected.", dir.display())
            }
            std::io::ErrorKind::PermissionDenied => format!("Access to \"{}\" was denied.", dir.display()),
            _ => format!("Can't open \"{}\": {e}", dir.display()),
        },
    }
}

fn history_path() -> Option<PathBuf> {
    Prefs::path().map(|p| p.with_file_name("history.json"))
}

fn load_history() -> Vec<HistoryRecord> {
    history_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_history(records: &[HistoryRecord]) {
    let Some(path) = history_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string(records) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

// ---- sidebar / preview / search helpers -------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarKind {
    Home,
    Pin,
    Tree,
    RecycleBin,
    ThisPc,
    Drive,
}

/// One row of the sidebar.
#[derive(Clone, Debug)]
pub struct SidebarTarget {
    pub location: Location,
    pub label: String,
    pub depth: usize,
    /// Index into the pins, for pinned folders.
    pub pin: Option<usize>,
    /// Can be expanded in the tree.
    pub tree: bool,
    pub kind: SidebarKind,
}

/// Subfolders of `dir`, sorted naturally (links and hidden items follow `vis`).
pub fn list_subfolders(dir: &Path, vis: fs::Visibility) -> Result<Vec<PathBuf>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| describe_open_error(dir, &e))?;
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| {
            e.metadata().is_ok_and(|m| m.is_dir() && vis.allows(fs::attributes(&m)))
                || (e.file_type().is_ok_and(|t| t.is_symlink()) && e.path().is_dir())
        })
        .map(|e| e.path())
        .collect();
    v.sort_by(|a, b| {
        fs::natural_cmp(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    });
    Ok(v)
}

#[derive(Clone, Copy)]
enum PreviewRead {
    Text,
    Image,
    Folder,
}

enum PreviewKind {
    Read(PreviewRead),
    Ready(PreviewContent),
}

struct PreviewJob {
    key: u64,
    entry: Arc<Entry>,
    read: PreviewRead,
    image_bounds: Option<(u32, u32)>,
    cancel: Arc<AtomicBool>,
}

fn start_preview_worker(tx: mpsc::Sender<Msg>) -> async_channel::Sender<Option<PreviewJob>> {
    // A blocked read leaves a second worker free. Only the newest queued job is kept.
    let (sender, jobs) = async_channel::bounded::<Option<PreviewJob>>(1);
    for _ in 0..2 {
        let (jobs, tx) = (jobs.clone(), tx.clone());
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv_blocking() {
                if jobs.is_closed() {
                    break;
                }
                let Some(job) = job else { continue };
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let content = read_preview(&job);
                if !job.cancel.load(Ordering::Relaxed)
                    && tx.send(Msg::Preview { key: job.key, content }).is_err()
                {
                    break;
                }
            }
        });
    }
    sender
}

fn same_preview_entry(a: &Entry, b: &Entry) -> bool {
    a.path == b.path && a.name == b.name && a.is_dir == b.is_dir
        && a.modified == b.modified && a.size == b.size && a.attrs == b.attrs
        && a.is_real() == b.is_real()
}

const IMAGE_EXTS: [&str; 9] = ["png", "jpg", "jpeg", "gif", "bmp", "webp", "ico", "tif", "tiff"];
const TEXT_EXTS: [&str; 40] = [
    "txt", "md", "log", "csv", "tsv", "json", "toml", "yaml", "yml", "xml", "ini", "cfg", "conf", "rs", "py", "js", "ts", "tsx", "jsx",
    "c", "h", "cpp", "hpp", "cs", "go", "java", "kt", "rb", "php", "sh", "ps1", "bat", "cmd", "html", "htm", "css", "sql", "lua",
    "gitignore", "editorconfig",
];
/// Largest image decoded for the preview.
pub const PREVIEW_IMAGE_MAX: u64 = 40 * 1024 * 1024;
/// Bytes of text read for the preview.
pub const PREVIEW_TEXT_MAX: usize = 64 * 1024;
const PREVIEW_OFFLINE: &str = "This file is online-only or offline. Ferrule doesn't download it just to preview it.";

/// What preview a single entry gets (no disk access).
fn preview_kind(e: &Entry) -> PreviewKind {
    if !e.is_real() {
        return PreviewKind::Ready(PreviewContent::Message("No preview for this item.".into()));
    }
    if e.content_unavailable() {
        return PreviewKind::Ready(PreviewContent::Message(PREVIEW_OFFLINE.into()));
    }
    if e.is_dir {
        return if e.attrs & fs::ATTR_REPARSE != 0 {
            PreviewKind::Ready(PreviewContent::Folder { stats: None, measuring: false })
        } else {
            PreviewKind::Read(PreviewRead::Folder)
        };
    }
    let ext = Path::new(&e.name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if let Some(kind) = media::Kind::from_extension(&ext) {
        return PreviewKind::Ready(PreviewContent::Media(kind));
    }
    let name_ext = e.name.trim_start_matches('.').to_lowercase();
    if IMAGE_EXTS.contains(&ext.as_str()) {
        if e.size > PREVIEW_IMAGE_MAX {
            return PreviewKind::Ready(PreviewContent::Thumbnail);
        }
        return PreviewKind::Read(PreviewRead::Image);
    }
    if TEXT_EXTS.contains(&ext.as_str()) || (ext.is_empty() && TEXT_EXTS.contains(&name_ext.as_str())) {
        return PreviewKind::Read(PreviewRead::Text);
    }
    // Anything else uses the shell thumbnail, when one exists.
    PreviewKind::Ready(PreviewContent::Thumbnail)
}

fn read_preview(job: &PreviewJob) -> PreviewContent {
    let path = &job.entry.path;
    #[cfg(windows)]
    {
        // The directory entry could have changed since it was listed.
        use std::os::windows::fs::MetadataExt;
        match std::fs::metadata(path) {
            Ok(meta) if fs::content_unavailable(meta.file_attributes()) => {
                return PreviewContent::Message(PREVIEW_OFFLINE.into());
            }
            Ok(_) => {}
            Err(e) => return PreviewContent::Message(format!("Can't read this file: {e}")),
        }
    }
    match job.read {
        PreviewRead::Text => read_text_preview(path, &job.cancel),
        PreviewRead::Image => read_image_preview(path, job.image_bounds, &job.cancel),
        PreviewRead::Folder => PreviewContent::Folder { stats: Some(fs::tree_stats(path, &job.cancel)), measuring: false },
    }
}

fn check_preview_cancelled(cancel: &AtomicBool) -> std::io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Preview cancelled"))
    } else {
        Ok(())
    }
}

fn read_preview_bytes(path: &Path, limit: usize, cancel: &AtomicBool) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    check_preview_cancelled(cancel)?;
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 64 * 1024];
    while bytes.len() < limit {
        check_preview_cancelled(cancel)?;
        let remaining = (limit - bytes.len()).min(chunk.len());
        let read = file.read(&mut chunk[..remaining])?;
        if read == 0 { break; }
        bytes.extend_from_slice(&chunk[..read]);
    }
    check_preview_cancelled(cancel)?;
    Ok(bytes)
}

fn read_image_preview(path: &Path, bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> PreviewContent {
    match read_preview_bytes(path, PREVIEW_IMAGE_MAX as usize + 1, cancel) {
        Ok(bytes) if bytes.len() as u64 > PREVIEW_IMAGE_MAX => PreviewContent::Thumbnail,
        Ok(bytes) => match decode_preview_image(&bytes, bounds, cancel) {
            Ok((image, dimensions)) => PreviewContent::Image { image: Arc::new(image), dimensions },
            Err(image::ImageError::Limits(_)) => PreviewContent::Message("This image is too large to preview.".into()),
            Err(_) => PreviewContent::Message("This image couldn't be decoded.".into()),
        },
        Err(e) => PreviewContent::Message(format!("Can't read this file: {e}")),
    }
}

fn decode_preview_image(bytes: &[u8], bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> image::ImageResult<(RenderImage, (u32, u32))> {
    use image::codecs::{gif::GifDecoder, webp::WebPDecoder};
    use image::{AnimationDecoder, ImageDecoder, ImageFormat, ImageReader};
    use std::io::Cursor;

    check_preview_cancelled(cancel)?;
    let format = image::guess_format(bytes)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    let mut dimensions = decoder.dimensions();

    let mut frames = match format {
        ImageFormat::Gif => {
            let mut gif = GifDecoder::new(Cursor::new(bytes))?;
            gif.set_limits(limits)?;
            preview_frames(gif.into_frames(), bounds, cancel)?
        }
        ImageFormat::WebP => {
            let mut webp = WebPDecoder::new(Cursor::new(bytes))?;
            webp.set_limits(limits)?;
            if webp.has_animation() {
                webp.set_background_color(image::Rgba([0, 0, 0, 0]))?;
                preview_frames(webp.into_frames(), bounds, cancel)?
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    if frames.is_empty() {
        check_preview_cancelled(cancel)?;
        let orientation = decoder.orientation()?;
        let mut image = image::DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        dimensions = (image.width(), image.height());
        let buffer = resize_preview_frame(image.into_rgba8(), bounds, cancel)?;
        frames.push(image::Frame::new(buffer));
    }
    for frame in &mut frames {
        // GPUI uploads render frames in BGRA order.
        for chunk in frame.buffer_mut().chunks_mut(64 * 1024) {
            check_preview_cancelled(cancel)?;
            for pixel in chunk.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
    }
    Ok((RenderImage::new(frames), dimensions))
}

fn resize_preview_frame(buffer: image::RgbaImage, bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> image::ImageResult<image::RgbaImage> {
    check_preview_cancelled(cancel)?;
    let Some((max_width, max_height)) = bounds else { return Ok(buffer) };
    let (width, height) = buffer.dimensions();
    if width <= max_width && height <= max_height {
        return Ok(buffer);
    }
    let scale = (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    let width = (f64::from(width) * scale).round().max(1.) as u32;
    let height = (f64::from(height) * scale).round().max(1.) as u32;
    Ok(image::imageops::resize(&buffer, width, height, image::imageops::FilterType::Triangle))
}

fn preview_frames(frames: image::Frames<'_>, bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> image::ImageResult<Vec<image::Frame>> {
    const FRAME_BYTES_MAX: usize = 64 * 1024 * 1024;
    let mut result = Vec::new();
    let mut bytes = 0;
    let mut frames = frames.take(121);
    loop {
        check_preview_cancelled(cancel)?;
        let Some(frame) = frames.next() else { break };
        if result.len() == 120 {
            result.truncate(1);
            break;
        }
        let frame = frame?;
        let delay = frame.delay();
        let buffer = resize_preview_frame(frame.into_buffer(), bounds, cancel)?;
        bytes += buffer.len();
        if bytes > FRAME_BYTES_MAX {
            result.truncate(1);
            break;
        }
        result.push(image::Frame::from_parts(buffer, 0, 0, delay));
    }
    Ok(result)
}

/// Reads at most [`PREVIEW_TEXT_MAX`] bytes; binary content is reported, not shown.
fn read_text_preview(p: &Path, cancel: &AtomicBool) -> PreviewContent {
    let mut buf = match read_preview_bytes(p, PREVIEW_TEXT_MAX + 1, cancel) {
        Ok(buf) => buf,
        Err(e) => return PreviewContent::Message(format!("Can't read this file: {e}")),
    };
    let truncated = buf.len() > PREVIEW_TEXT_MAX;
    buf.truncate(PREVIEW_TEXT_MAX);
    let utf16 = buf.starts_with(&[0xFF, 0xFE]);
    if !utf16 && buf.iter().take(4096).any(|&b| b == 0) {
        return PreviewContent::Message("This looks like a binary file; there's no text preview.".into());
    }
    // UTF-16 LE with BOM (common for Windows text files).
    let text = if utf16 {
        let units: Vec<u16> = buf[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        let start = if buf.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
        String::from_utf8_lossy(&buf[start..]).into_owned()
    };
    // Keep the pane light: at most 400 lines.
    let mut lines: Vec<&str> = text.lines().collect();
    let more_lines = lines.len() > 400;
    lines.truncate(400);
    PreviewContent::Text { text: lines.join("\n").into(), truncated: truncated || more_lines }
}

/// A list entry for an item in the Recycle Bin: its original name and folder, date deleted.
pub fn recycled_entry(i: &shell::RecycledItem) -> Entry {
    let name = i.original.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| i.original.display().to_string());
    Entry {
        kind: fs::kind_for(&name, i.is_dir),
        name,
        path: i.data.clone(),
        is_dir: i.is_dir,
        size: if i.is_dir { 0 } else { i.size },
        modified: Some(i.deleted),
        hidden: false,
        system: false,
        attrs: 0,
        folder: i.original.parent().map(|p| p.display().to_string()),
        original: Some(i.original.clone()),
        drive: None,
    }
}

/// One line describing a search's state for its banner and announcements.
pub fn search_summary(t: &Tab) -> String {
    let n = t.all.len();
    let results = format!("{n} result{}", if n == 1 { "" } else { "s" });
    let Some(info) = &t.search else { return results };
    let skipped = if info.skipped_count > 0 {
        format!(
            " Incomplete: {} folder{} couldn't be read.",
            info.skipped_count,
            if info.skipped_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    match info.state {
        SearchState::Running => match &info.current {
            Some(d) => format!("Searching {}… {results} so far.{skipped}", d.display()),
            None => format!("Searching… {results} so far.{skipped}"),
        },
        SearchState::Finished if n == 0 => format!("Search finished: no results.{skipped}"),
        SearchState::Finished => format!("Search finished: {results}.{skipped}"),
        SearchState::Stopped => format!("Search stopped: {results} so far (not every folder was searched).{skipped}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // gpui's own `test` macro is glob-imported above; use the standard one.
    use core::prelude::v1::test;

    #[test]
    fn grid_hit_testing_and_boxes_agree() {
        let g = Grid::new(ViewMode::MediumIcons, 600.);
        assert!(g.cols >= 4);
        let c = g.cell(g.cols + 1);
        let inside = point(c.origin.x + px(5.), c.origin.y + px(5.));
        assert_eq!(g.item_at(inside, 100), Some(g.cols + 1));
        assert_eq!(g.item_at(inside, g.cols), None, "past the last item");
        let r = Bounds::new(point(px(0.), px(0.)), size(px(PAD_X + g.cell_w * 1.5), px(PAD_Y + g.cell_h * 1.5)));
        assert_eq!(g.items_in(r, 100), vec![0, 1, g.cols, g.cols + 1]);
        let d = Grid::new(ViewMode::Details, 600.);
        assert_eq!(d.cols, 1);
        assert_eq!(d.item_at(point(px(300.), px(PAD_Y + ROW_HEIGHT * 2.5)), 10), Some(2));
        assert_eq!(d.rows(10), 10);
    }

    #[test]
    fn peek_hover_is_limited_to_the_control_bands() {
        let (header, transport) = peek_control_regions(Bounds::new(point(px(100.), px(200.)), size(px(400.), px(300.))));
        assert!(header.contains(&point(px(300.), px(220.))));
        assert!(transport.contains(&point(px(300.), px(475.))));
        assert!(!header.contains(&point(px(300.), px(350.))));
        assert!(!transport.contains(&point(px(300.), px(350.))));
        assert!(!header.contains(&point(px(99.), px(220.))));
    }

    #[test]
    fn columns_fit_narrow_windows() {
        let wanted = Columns { folder: None, date: Some(170.), kind: Some(140.), size: Some(110.), checkbox: false };
        assert_eq!(Columns::fit(wanted, 1400.), wanted, "wide windows keep the chosen widths");
        let mid = Columns::fit(wanted, 560.);
        let used: f32 = [mid.date, mid.kind, mid.size].iter().flatten().sum();
        assert!(used <= 560. - NAME_MIN, "Name keeps its minimum: {mid:?}");
        let narrow = Columns::fit(wanted, 330.);
        assert!(narrow.kind.is_none(), "least important column hides first: {narrow:?}");
        assert!(narrow.size.is_some());
    }

    #[test]
    fn text_preview_is_bounded_and_rejects_binary() {
        let t = fs::tests::TempDir::new("preview");
        let cancel = AtomicBool::new(false);
        std::fs::write(t.0.join("a.txt"), "x\n".repeat(100_000)).unwrap();
        match read_text_preview(&t.0.join("a.txt"), &cancel) {
            PreviewContent::Text { text, truncated } => assert!(truncated && text.lines().count() == 400),
            other => panic!("{other:?}"),
        }
        std::fs::write(t.0.join("b.bin"), [0u8, 1, 2, 0, 5]).unwrap();
        assert!(matches!(read_text_preview(&t.0.join("b.bin"), &cancel), PreviewContent::Message(_)));
        std::fs::write(t.0.join("utf16.txt"), [0xff, 0xfe, b'A', 0, b'B', 0]).unwrap();
        assert!(matches!(read_text_preview(&t.0.join("utf16.txt"), &cancel),
            PreviewContent::Text { text, truncated: false } if text.as_ref() == "AB"));
        let subs = list_subfolders(&t.0, fs::Visibility::default()).unwrap();
        assert!(subs.is_empty());
    }

    #[test]
    fn image_preview_preserves_colors_and_checks_dimensions() {
        use image::ImageEncoder;

        let encode = |width| {
            let mut bytes = Vec::new();
            let rgba = [255, 0, 128, 255].repeat(width as usize);
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(&rgba, width, 1, image::ExtendedColorType::Rgba8)
                .unwrap();
            bytes
        };
        let cancel = AtomicBool::new(false);
        let (image, original) = decode_preview_image(&encode(4), Some((2, 2)), &cancel).unwrap();
        assert_eq!(original, (4, 1));
        assert_eq!(i32::from(image.size(0).width), 2);
        let (image, _) = decode_preview_image(&encode(1), None, &cancel).unwrap();
        assert_eq!(image.as_bytes(0), Some(&[128, 0, 255, 255][..]));
        assert!(matches!(decode_preview_image(&encode(8193), None, &cancel), Err(image::ImageError::Limits(_))));
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            decode_preview_image(&encode(4), Some((2, 2)), &cancel),
            Err(image::ImageError::IoError(error)) if error.kind() == std::io::ErrorKind::Interrupted
        ));
    }

    #[test]
    fn preview_reuses_relisted_entries_but_detects_file_changes() {
        let dir = fs::tests::TempDir::new("preview-refresh");
        let path = dir.0.join("sample.txt");
        std::fs::write(&path, "first").unwrap();
        let entry = || Arc::new(fs::entry_from(path.clone(), std::fs::metadata(&path).unwrap()));

        let before = entry();
        let relisted = entry();
        assert!(!Arc::ptr_eq(&before, &relisted));
        assert!(same_preview_entry(&before, &relisted));

        std::fs::write(&path, "a longer second version").unwrap();
        assert!(!same_preview_entry(&before, &entry()));
    }
}
