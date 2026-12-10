//! Explorer window state and behaviour: tabs, history, selection, async listing, live
//! updates, file operations, menus and dialogs. Rendering lives in `view.rs`.

use std::cell::{Cell, RefCell};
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
use crate::prefs::{NewTabTarget, Prefs, Startup, TextSize, ThemePref, ViewMode};
use crate::win;
use crate::panes::{self, Layout, Zone};
use crate::{icons, media, pdf, preview, shell, wic};

mod workspace;
pub use workspace::{DockHint, PaneGeom};

actions!(
    folio,
    [
        NewTab, CloseTab, NextTab, PrevTab, Back, Forward, Up, Refresh, EditPath, ToggleHidden, ToggleProtected,
        NewFolder, Paste, FocusFilter, FocusList, OpenSelected, SelectNext, SelectPrev, ExtendNext,
        ExtendPrev, SelectFirst, SelectLast, ExtendFirst, ExtendLast, PageDown, PageUp, ExtendPageDown,
        ExtendPageUp, SelectAll, ClearSelection, Rename, Delete, DeletePermanently, Copy, Cut, CopyPath,
        Properties, ContextMenu, CompletionNext, CompletionPrev, AcceptCompletion, CancelEdit, ClearFilter,
        ClearPillSearch, CancelRename, MenuNext, MenuPrev, MenuConfirm, MenuClose, MenuOpenSub, MenuCloseSub, DialogCancel, Undo, ReopenClosedTab, ShowHistory,
        SelectLeft, SelectRight, ExtendLeft, ExtendRight, CursorNext, CursorPrev, CursorLeft, CursorRight, CursorFirst,
        CursorLast, CursorPageDown, CursorPageUp, ToggleCursorSelection, ViewLarger, ViewSmaller, ViewDetails, ViewList,
        ViewSmallIcons, ViewMediumIcons, ViewLargeIcons, ActivateTab1, ActivateTab2, ActivateTab3, ActivateTab4,
        ActivateTab5, ActivateTab6, ActivateTab7, ActivateTab8, ActivateLastTab, DuplicateTab, FocusNextPane,
        FocusPrevPane, TogglePreview, ToggleDetailsPane, ToggleCommandBar, SidebarNext, SidebarPrev, SidebarOpen, SidebarExpand,
        SidebarCollapse, PinUp, PinDown, ShellMenu, PeekNextControl, PeekPreviousControl, CancelCollectionName,
        WebFieldNext, WebFieldPrev, NextSplitPane, PrevSplitPane, SplitRight, SplitDown, ToggleMaximizePane,
        MoveTabToNextPane, MoveTabToPrevPane, MoveTabLeft, MoveTabRight, LayoutSingle, LayoutSideBySide, LayoutFourPanes,
        PaneMenu
    ]
);

pub const CONTEXT: &str = "Explorer";
pub const LIST_CONTEXT: &str = "FileList";
pub const PEEK_CONTEXT: &str = "Peek";
/// Matches DWM's Windows 11 round-corner radius, which clips Peek's native video window.
pub const PEEK_CORNER_RADIUS: f32 = 8.;
/// Width of Peek's outline; content inside it is rounded by the radius less this.
pub const PEEK_BORDER: f32 = 1.;
pub const PEEK_HEADER_HEIGHT: f32 = 44.;
/// Peek's focusable controls: the header's, then the transport's.
pub const PEEK_HEADER_CONTROLS: usize = 9;
pub const PEEK_CONTROL_COUNT: usize = PEEK_HEADER_CONTROLS + 4;
pub const PEEK_VOLUME_CONTROL: usize = PEEK_CONTROL_COUNT - 1;
/// Seeks sent at most this often while scrubbing; the last position is sent on release.
const PEEK_SCRUB_INTERVAL: Duration = Duration::from_millis(80);
/// After a release the dragged position stays shown while the player catches up (no snapback).
const PEEK_SCRUB_HOLD: Duration = Duration::from_millis(800);
/// The transport stays this long after the pointer leaves it (no flicker at the edge).
/// Largest file Copy image reads into memory.
const COPY_IMAGE_MAX_BYTES: u64 = 256 << 20;
const PEEK_TRANSPORT_LINGER: Duration = Duration::from_millis(600);
pub const PEEK_TRANSPORT_HEIGHT: f32 = 42.;
/// Longest Peek waits, hidden, for a video's size before showing anyway.
const PEEK_SHOW_WAIT: Duration = media::VIDEO_SIZE_WAIT;
/// Longest Peek waits, hidden, for an image's header dimensions.
const PEEK_IMAGE_HEADER_WAIT: Duration = Duration::from_millis(150);

/// Logs what Peek draws, only when it changes (`FOLIO_DEBUG=1`).
pub fn peek_debug_state(state: impl FnOnce() -> String) {
    if std::env::var_os("FOLIO_DEBUG").is_none() {
        return;
    }
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let state = state();
    let mut last = LAST.lock().unwrap();
    if *last != state {
        peek_debug(|| format!("draws {state}"));
        *last = state;
    }
}

/// Peek lifecycle diagnostics on stderr with `FOLIO_DEBUG=1`.
pub fn peek_debug(msg: impl FnOnce() -> String) {
    if std::env::var_os("FOLIO_DEBUG").is_some() {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let t = START.get_or_init(Instant::now).elapsed().as_millis();
        eprintln!("peek {t:>7}ms: {}", msg());
    }
}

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
    /// Wide tiles with a usage bar (drives in This PC).
    pub tiles: bool,
}

impl Grid {
    /// This PC's drive tiles: icon, name, usage bar and free space, several per row.
    pub fn tiles(width: f32) -> Self {
        let inner = (width - 2. * PAD_X - 12.).max(80.);
        let cell_w = 300.;
        let cols = ((inner / cell_w).floor() as usize).max(1);
        Grid { mode: ViewMode::MediumIcons, cols, cell_w, cell_h: 68., icon: 48., tiles: true }
    }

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
        Grid { mode, cols, cell_w, cell_h, icon, tiles: false }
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
    /// Name's width: the chosen width, narrowed (never below [`NAME_MIN`]) when the window
    /// is too small for every column. Space left after the last column stays empty.
    pub name: f32,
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
        let others: f32 = [c.folder, c.date, c.kind, c.size].iter().flatten().sum();
        let room = width - 2. * PAD_X - 16. - if c.checkbox { 24. } else { 0. } - others;
        c.name = wanted.name.min(room.max(NAME_MIN));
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
    /// An image is decoding: its shell thumbnail shows meanwhile, sized by the header's
    /// dimensions (when read) so the final image doesn't change Peek's size.
    ImagePending { dimensions: Option<(u32, u32)> },
    /// `dimensions` are the source pixels (after orientation); `full` means the texture has
    /// every source pixel (no display downscale), so zooming past it gains nothing.
    Image { image: Arc<RenderImage>, dimensions: (u32, u32), alpha: bool, full: bool, info: Arc<Vec<(String, String)>> },
    Text(Arc<preview::TextDoc>),
    Table(Arc<preview::Table>),
    Hex { bytes: Arc<[u8]>, truncated: bool },
    Pdf(Arc<pdf::PdfInfo>),
    /// The content is a PDF (found by sniffing); the UI starts the PDF viewer.
    PdfFound,
    Media(media::Kind),
    Folder { stats: Option<DirStats>, measuring: bool },
    Thumbnail,
    Message(String),
}

pub struct Preview {
    pub key: u64,
    pub entry: Arc<Entry>,
    pub content: PreviewContent,
    cancel: Arc<AtomicBool>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZoomTarget {
    Step(f32),
    Fit,
    Actual,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageZoom {
    pub zoom: f32,
    pub offset: (f32, f32),
}

/// Peek's draggable transport sliders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrubTrack {
    Position,
    Volume,
}

pub struct PeekScrub {
    pub track: ScrubTrack,
    pub fraction: f32,
    last_sent: Instant,
}

/// Whether a throttled scrub update should be sent now (always on release).
fn scrub_due(last_sent: Instant, now: Instant, release: bool) -> bool {
    release || now.duration_since(last_sent) >= PEEK_SCRUB_INTERVAL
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
        KeyBinding::new("ctrl-f6", NextSplitPane, nav),
        KeyBinding::new("ctrl-shift-f6", PrevSplitPane, nav),
        KeyBinding::new("ctrl-\\", SplitRight, e),
        KeyBinding::new("ctrl-shift-\\", SplitDown, e),
        KeyBinding::new("ctrl-|", SplitDown, e),
        KeyBinding::new("ctrl-shift-m", ToggleMaximizePane, e),
        KeyBinding::new("ctrl-alt-pagedown", MoveTabToNextPane, e),
        KeyBinding::new("ctrl-alt-pageup", MoveTabToPrevPane, e),
        KeyBinding::new("ctrl-shift-pagedown", MoveTabRight, nav),
        KeyBinding::new("ctrl-shift-pageup", MoveTabLeft, nav),
        KeyBinding::new("alt-shift-m", PaneMenu, e),
        KeyBinding::new("f6", FocusNextPane, e),
        KeyBinding::new("shift-f6", FocusPrevPane, e),
        KeyBinding::new("alt-p", TogglePreview, e),
        KeyBinding::new("alt-shift-p", ToggleDetailsPane, e),
        KeyBinding::new("ctrl-shift-b", ToggleCommandBar, e),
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
        KeyBinding::new("ctrl-d", Delete, l),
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
        KeyBinding::new("escape", CancelCollectionName, Some("CollectionName > Input")),
        KeyBinding::new("escape", CancelCollectionName, Some("WebProvider > Input")),
        KeyBinding::new("tab", WebFieldNext, Some("WebProvider > Input")),
        KeyBinding::new("shift-tab", WebFieldPrev, Some("WebProvider > Input")),
        KeyBinding::new("escape", ClearPillSearch, Some("PillSearch > Input")),
        KeyBinding::new("down", MenuNext, Some("Menu")),
        KeyBinding::new("up", MenuPrev, Some("Menu")),
        KeyBinding::new("enter", MenuConfirm, Some("Menu")),
        KeyBinding::new("space", MenuConfirm, Some("Menu")),
        KeyBinding::new("escape", MenuClose, Some("Menu")),
        KeyBinding::new("right", MenuOpenSub, Some("Menu")),
        KeyBinding::new("left", MenuCloseSub, Some("Menu")),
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

    /// The entry a row or check box drawn as item `ix` showing `path` of tab `tab` refers to
    /// now: `None` if this isn't that tab (another pane's row) or the item is gone, else where
    /// `path` is after any refresh that moved it.
    pub fn resolve_item(&self, tab: u64, ix: usize, path: &Path) -> Option<usize> {
        if self.id != tab {
            return None;
        }
        match self.entries.get(ix) {
            Some(e) if e.path == path => Some(ix),
            _ => self.index_of(path),
        }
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

#[derive(Clone)]
pub enum MenuItem {
    Action {
        label: String,
        shortcut: Option<&'static str>,
        enabled: bool,
        checked: Option<bool>,
        danger: bool,
        /// Icon in the left column (a check mark takes its place when `checked`).
        icon: Option<&'static str>,
        /// The default action (bold, like Windows' menus).
        bold: bool,
        /// Colour of the icon (a collection's colour), instead of the muted default.
        tint: Option<Hsla>,
        handler: Handler,
    },
    Separator,
    /// A small label above a group (not selectable).
    Heading(&'static str),
    /// Opens `items` beside the menu (hover, click, Right or Enter).
    Submenu { label: String, icon: Option<&'static str>, items: Vec<MenuItem> },
    /// One square of a grid (consecutive cells share a row that wraps): a colour swatch or an icon.
    Cell {
        label: String,
        /// A swatch of this colour; with neither this nor `icon`, a "none" mark.
        swatch: Option<Hsla>,
        icon: Option<&'static str>,
        tint: Option<Hsla>,
        selected: bool,
        handler: Handler,
    },
}

pub fn submenu(label: impl Into<String>, icon: &'static str, items: Vec<MenuItem>) -> MenuItem {
    MenuItem::Submenu { label: label.into(), icon: Some(icon), items }
}

pub fn cell(
    label: impl Into<String>,
    swatch: Option<Hsla>,
    icon: Option<&'static str>,
    tint: Option<Hsla>,
    selected: bool,
    handler: impl Fn(&mut Explorer, &mut Window, &mut Context<Explorer>) + 'static,
) -> MenuItem {
    MenuItem::Cell { label: label.into(), swatch, icon, tint, selected, handler: Rc::new(handler) }
}

pub fn item(label: impl Into<String>, handler: impl Fn(&mut Explorer, &mut Window, &mut Context<Explorer>) + 'static) -> MenuItem {
    MenuItem::Action {
        label: label.into(),
        shortcut: None,
        enabled: true,
        checked: None,
        danger: false,
        icon: None,
        bold: false,
        tint: None,
        handler: Rc::new(handler),
    }
}

impl MenuItem {
    fn icon(mut self, path: &'static str) -> Self {
        if let MenuItem::Action { icon, .. } = &mut self {
            *icon = Some(path);
        }
        self
    }
    fn tint(mut self, color: Option<Hsla>) -> Self {
        if let MenuItem::Action { tint, .. } = &mut self {
            *tint = color;
        }
        self
    }
    fn bold(mut self) -> Self {
        if let MenuItem::Action { bold, .. } = &mut self {
            *bold = true;
        }
        self
    }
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
        matches!(self, MenuItem::Action { enabled: true, .. } | MenuItem::Submenu { .. } | MenuItem::Cell { .. })
    }

    /// What a screen reader hears when the item is highlighted.
    pub fn label(&self) -> Option<&str> {
        match self {
            MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } | MenuItem::Cell { label, .. } => Some(label),
            _ => None,
        }
    }
}

pub struct Menu {
    pub label: String,
    pub position: Point<Pixels>,
    pub items: Vec<MenuItem>,
    pub highlighted: Option<usize>,
    /// Scroll beyond this height (always within the window).
    pub max_height: Option<Pixels>,
    /// The open submenu.
    pub sub: Option<SubMenu>,
}

pub struct SubMenu {
    /// The parent item it belongs to.
    pub parent: usize,
    pub items: Vec<MenuItem>,
    pub highlighted: Option<usize>,
    /// Keyboard steps go to the submenu (opened with Right or Enter) rather than the menu.
    pub keyboard: bool,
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

impl Modal {
    /// A "What happened" dialog over `results`.
    fn results(title: String, results: Vec<ops::ItemResult>, record: Option<(String, String)>) -> Self {
        // Rows wrap (error text) and vary in height, so the list measures each as it shows.
        let list = ListState::new(results.len(), ListAlignment::Top, px(320.));
        Modal::Results { title, results, record, list }
    }
}

pub enum Modal {
    Confirm {
        title: String,
        message: String,
        confirm: String,
        /// Label of the button that dismisses the dialog ("Cancel").
        cancel: String,
        /// A caption under the title, such as the location it's about.
        detail: Option<String>,
        danger: bool,
        on_confirm: Handler,
    },
    Properties(PropsInfo),
    History,
    Results {
        title: String,
        results: Vec<ops::ItemResult>,
        /// The History record shown (title, when), so Retry finds it even if newer ones arrived.
        record: Option<(String, String)>,
        /// Virtual list of `results` (only the rows in view are built).
        list: ListState,
    },
    /// Name a new collection (`target: None`, then add `add` to it) or rename one.
    CollectionName {
        target: Option<u64>,
        add: AddItems,
        error: Option<String>,
    },
    /// Add (`target: None`) or edit a Quickdraw web search. The text fields are
    /// `web_title_input`, `web_keyword_input` and `web_url_input`.
    WebProvider {
        target: Option<u64>,
        icon: crate::web::ProviderIcon,
        enabled: bool,
        error: Option<String>,
    },
}

/// Paths to add to a collection, each with whether it's a file (false: a folder).
pub type AddItems = Vec<(PathBuf, bool)>;

/// "1 item" / "3 items".
pub fn items_text(n: usize) -> String {
    format!("{n} item{}", if n == 1 { "" } else { "s" })
}

pub struct OpEntry {
    pub op: Operation,
    pub status: ops::Status,
    /// Clipboard sequence number when a cut was pasted; cleanup only if unchanged since.
    clip_seq: Option<u32>,
    /// Whether finishing this operation adds an undo step (undo operations don't).
    record_undo: bool,
    /// Last announced quarter of progress.
    announced: u8,
    /// When the operation started (to find recycled items for restore).
    pub started: std::time::SystemTime,
    /// The tab the operation was started from or dropped on (captured when it started): the
    /// only one whose selection shows what arrived, and only if it still shows `dest`.
    /// Its pane's status line also shows the operation's progress cue.
    pub receiver: Option<u64>,
    /// The card's "Apply to all" box for the conflict it shows.
    pub apply_all: bool,
    /// The conflict just answered (source, target) and when: the worker's next snapshots may
    /// still carry it for a moment, and the card mustn't flash it again.
    answered: Option<(PathBuf, PathBuf, Instant)>,
    /// The conflict last announced, so it's announced once, not on every tick.
    announced_conflict: Option<(PathBuf, PathBuf)>,
}

impl OpEntry {
    fn new(op: Operation, clip_seq: Option<u32>, record_undo: bool, receiver: Option<u64>) -> Self {
        let status = op.snapshot();
        OpEntry {
            op,
            status,
            clip_seq,
            record_undo,
            announced: 0,
            started: std::time::SystemTime::now(),
            receiver,
            apply_all: false,
            answered: None,
            announced_conflict: None,
        }
    }
}

/// How a finished operation's card reads.
#[derive(Clone, Debug, PartialEq)]
pub enum CardState {
    /// Everything that wasn't skipped by choice was done; fades out on its own.
    Done,
    /// Stopped by the user; fades out on its own.
    Cancelled,
    /// Some items failed: stays until dismissed. `expanded` shows the list.
    Problem { expanded: bool },
    /// Undo was chosen on the card; fades out on its own.
    Undone,
}

/// A finished operation's card in the floating stack (live ones are drawn from `ops`).
pub struct OpCard {
    pub id: u64,
    pub kind: Kind,
    pub state: CardState,
    pub title: String,
    /// The same second line as while it ran ("To Desktop\sample").
    pub context: String,
    /// How far it got (the bar).
    pub fraction: f32,
    pub note: String,
    /// Failed items: name and reason.
    pub problems: Vec<(String, String)>,
    /// Failed / cancelled items Retry would try again.
    pub retryable: usize,
    /// The History record (title, when): Retry and Details look it up by this.
    pub record: (String, String),
    /// Undo stack depth right after this operation's step was pushed: Undo on the card
    /// is offered only while that step is still the top one.
    pub undo_depth: Option<usize>,
    /// Items the Recycle Bin undo restores (for the Undone note).
    pub done: usize,
    /// Time left before it fades out (None: stays until dismissed). Paused while hovered.
    pub left: Option<Duration>,
    pub ttl: Duration,
    pub hovered: bool,
    pub receiver: Option<u64>,
}

/// How long finished cards stay: done, cancelled / undone.
pub const CARD_DONE_TTL: Duration = Duration::from_secs(5);
pub const CARD_BRIEF_TTL: Duration = Duration::from_secs(3);
/// Finished cards kept at once (older ones go first).
const MAX_CARDS: usize = 3;

/// A folder for the operation card: relative to the user profile (`Desktop\sample`) when it's
/// inside it, else the full path (`D:\CORE ASSETS`).
pub fn short_dir(path: &Path, home: Option<&Path>) -> String {
    if let Some(rest) = home.and_then(|h| path.strip_prefix(h).ok()) {
        if !rest.as_os_str().is_empty() {
            return rest.display().to_string();
        }
    }
    path.display().to_string()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from)
}

/// "Copying 12 items" / "Recycling \"report.pdf\"".
pub fn op_title(kind: Kind, sources: &[PathBuf]) -> String {
    let what = match sources {
        [one] => format!("\u{201c}{}\u{201d}", one.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()),
        _ => items_text(sources.len()),
    };
    let verb = if kind == Kind::Undo { "Undoing" } else { kind.verb() };
    format!("{verb} {what}")
}

/// The card's second line while running: where items go, or where they come from.
pub fn op_context(kind: Kind, sources: &[PathBuf], dest: Option<&Path>, home: Option<&Path>) -> String {
    match (kind, dest) {
        (Kind::Undo, _) => "Back to where they were".into(),
        (_, Some(d)) => format!("To {}", short_dir(d, home)),
        (_, None) => match sources.first().and_then(|s| s.parent()) {
            Some(p) => format!("From {}", short_dir(p, home)),
            None => String::new(),
        },
    }
}

/// The past-tense verb for a finished card ("Recycled 607 items").
pub fn op_past(kind: Kind) -> &'static str {
    match kind {
        Kind::Copy => "Copied",
        Kind::Move => "Moved",
        Kind::Recycle => "Recycled",
        Kind::DeletePermanently => "Deleted",
        Kind::Undo => "Undid",
    }
}

/// "copied" / "moved"… for "3 items couldn't be copied".
fn op_passive(kind: Kind) -> &'static str {
    match kind {
        Kind::Copy => "copied",
        Kind::Move => "moved",
        Kind::Recycle => "recycled",
        Kind::DeletePermanently => "deleted",
        Kind::Undo => "undone",
    }
}

/// "Copy cancelled".
fn op_noun(kind: Kind) -> &'static str {
    match kind {
        Kind::Copy => "Copy",
        Kind::Move => "Move",
        Kind::Recycle => "Recycle",
        Kind::DeletePermanently => "Delete",
        Kind::Undo => "Undo",
    }
}

/// Builds the card for a finished operation from its counts.
#[allow(clippy::too_many_arguments)]
pub fn finished_card(
    id: u64,
    kind: Kind,
    sources: &[PathBuf],
    dest: Option<&Path>,
    home: Option<&Path>,
    status: &ops::Status,
    record: (String, String),
    undo_depth: Option<usize>,
    receiver: Option<u64>,
) -> OpCard {
    let done = status.count(|o| *o == Outcome::Done);
    let skipped = status.count(|o| matches!(o, Outcome::Skipped(_)));
    let cancelled = status.count(|o| *o == Outcome::Cancelled);
    let total = status.results.len();
    let problems: Vec<(String, String)> = status
        .results
        .iter()
        .chain(status.details.iter())
        .filter_map(|r| match &r.outcome {
            Outcome::Failed(why) | Outcome::Partial(why) => {
                Some((r.source.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| r.source.display().to_string()), why.clone()))
            }
            _ => None,
        })
        .collect();
    let failed_top = status.count(|o| matches!(o, Outcome::Failed(_) | Outcome::Partial(_)));
    let retryable = if kind == Kind::Undo { 0 } else { failed_top + cancelled };
    let base = match (kind, dest) {
        (Kind::Recycle, _) => "Moved to Recycle Bin".to_string(),
        (Kind::Undo, _) => "Put back where they were".to_string(),
        (_, Some(d)) => format!("To {}", short_dir(d, home)),
        (_, None) => op_context(kind, sources, None, home),
    };
    let context = op_context(kind, sources, dest, home);
    let fraction = if total == 0 { 1.0 } else { done as f32 / total as f32 };
    let (state, title, note, left, ttl) = if !problems.is_empty() {
        let n = problems.len();
        let title = format!("{} couldn\u{2019}t be {}", items_text(n), op_passive(kind));
        let note = format!("{base} \u{b7} {done} of {total} {}", op_passive(kind));
        (CardState::Problem { expanded: false }, title, note, None, CARD_DONE_TTL)
    } else if cancelled > 0 {
        let note = format!("{done} of {} completed before cancel", items_text(total));
        (CardState::Cancelled, format!("{} cancelled", op_noun(kind)), note, Some(CARD_BRIEF_TTL), CARD_BRIEF_TTL)
    } else {
        let title = format!("{} {}", op_past(kind), items_text(done));
        // The context line already says where; this says what happened.
        let what = match kind {
            Kind::Recycle => "Moved to Recycle Bin".to_string(),
            _ => format!("{done} of {total} {}", op_passive(kind)),
        };
        let note = if skipped > 0 { format!("{what} \u{b7} {skipped} skipped") } else { what };
        (CardState::Done, title, note, Some(CARD_DONE_TTL), CARD_DONE_TTL)
    };
    OpCard { id, kind, state, title, context, fraction, note, problems, retryable, record, undo_depth, done, left, ttl, hovered: false, receiver }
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
    /// Candidates for retry. Existence is checked on a worker when retry is requested.
    pub fn retryable(&self) -> impl Iterator<Item = &PathBuf> {
        self.results
            .iter()
            .filter(|r| self.kind != Kind::Undo && matches!(r.outcome, Outcome::Failed(_) | Outcome::Partial(_) | Outcome::Cancelled))
            .map(|r| &r.source)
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

#[derive(Clone)]
pub struct Renaming {
    pub path: PathBuf,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResizeTarget {
    Sidebar,
    Name,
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

/// See `Explorer::hint_cache`.
type HintCache = (PathBuf, (bool, bool, bool), u64, Result<Kind, String>);

/// A folder a file drag is over: what `hover_drop` needs to redo the hint.
#[derive(Clone)]
struct HoverDrop {
    sources: Rc<DragSources>,
    dest: PathBuf,
    position: Point<Pixels>,
    /// From another app (already false for items this window dragged out and back).
    external: bool,
}

#[derive(Clone, PartialEq)]
pub struct DropHint {
    pub target: PathBuf,
    pub text: String,
    pub ok: bool,
    pub position: Point<Pixels>,
}

/// Items dragged inside Folio.
#[derive(Clone)]
pub struct DraggedItems {
    // GPUI stores the value while drawing, then calls the constructor at drag start.
    pub paths: std::cell::RefCell<Arc<[PathBuf]>>,
}

pub struct DragChip {
    /// Where the press was inside the drag source. GPUI keeps the preview at that same offset
    /// from the cursor, so the chip is shifted by it to sit next to the cursor instead.
    pub offset: Point<Pixels>,
    pub text: String,
    /// Drawn under the dragged tab rather than beside the cursor, so it never covers the tab
    /// strip's insertion marker.
    pub below: bool,
    /// Drawn this far right of the dragged element's left edge, level with the cursor (a
    /// collection heading: just past the sidebar, so it never covers the sidebar's drop line).
    pub right_of: Option<Pixels>,
}

/// Where a dragged collection item would be dropped in the sidebar (see `Explorer::pin_drop`).
#[derive(Clone, PartialEq)]
pub struct PinDrop {
    pub from: u64,
    pub ix: usize,
    pub path: PathBuf,
    pub to: u64,
    /// Insertion index in `to`'s items (its length: after the last).
    pub at: usize,
}

/// A folder's name for messages (the whole path for a drive root or share).
pub fn folder_label(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

impl Render for DragChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::ActiveTheme;
        let chip = div()
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .bg(cx.theme().secondary)
            .border_1()
            .border_color(cx.theme().border)
            .text_color(cx.theme().foreground)
            .child(self.text.clone());
        if let Some(x) = self.right_of {
            // The preview's origin tracks the dragged element's top-left; centre on the cursor.
            return div().pl(x).pt((self.offset.y - px(12.)).max(px(0.))).child(chip);
        }
        if self.below {
            // The preview's origin tracks the dragged tab's top-left (the cursor keeps its press
            // offset), so this clears the 30px tab and sits over the address row.
            return div().pl(self.offset.x + px(12.)).pt(px(36.)).child(chip);
        }
        if self.offset == Point::default() {
            return chip;
        }
        // Just below-right of the cursor, above the drop hint (view.rs, `left`/`top` of the hint).
        div().pl(self.offset.x + px(20.)).pt(self.offset.y + px(6.)).child(chip)
    }
}

/// One dragged item, described once per drag for drop hints.
struct DragSource {
    key: String,
    /// Lexical key of the folder holding it.
    parent: Option<String>,
    is_dir: bool,
    volume: String,
}

/// The items of a drag, described once so hovering over targets never touches the disk.
pub(crate) struct DragSources {
    /// Tells drags apart (the drop hint cache is per drag).
    id: u64,
    paths: Vec<PathBuf>,
    items: Vec<DragSource>,
}

impl DragSources {
    fn new(paths: &[PathBuf], is_dir: impl Fn(&Path) -> bool) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let items = paths
            .iter()
            .map(|p| DragSource {
                key: lexical_key(p),
                parent: p.parent().map(lexical_key),
                is_dir: is_dir(p),
                volume: fs::volume_root(p),
            })
            .collect();
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), paths: paths.to_vec(), items }
    }
}

/// Items this window dragged out to the shell, until that drag ends.
struct DragOut {
    generation: u64,
    len: usize,
    keys: HashSet<String>,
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
    Pdf { key: u64, reply: pdf::Reply },
    /// `receiver`: the tab the restore was started from (see `OpEntry::receiver`).
    RestoreDone { results: Vec<(PathBuf, Result<PathBuf, String>)>, receiver: u64 },
    Completions { generation: u64, list: Vec<String> },
    TypedPath { generation: u64, raw: String, path: PathBuf, result: Result<bool, String> },
    Drives(Vec<DriveInfo>),
    /// Whether collection folders exist (checked off the UI thread).
    FolderStatus(Vec<(PathBuf, bool)>),
    FsChanged(Vec<PathBuf>),
    QuickAccessReady,
    /// Text for the screen-reader live region, from a worker thread.
    Announce(String),
    RetryReady { kind: Kind, dest: Option<PathBuf>, items: Vec<PathBuf>, receiver: u64 },
    PropsRows { key: u64, rows: Vec<(String, String)>, needs_stats: bool },
    PropsStats { key: u64, stats: DirStats },
    /// The shell drag loop for drag-out `generation` returned (the drop is over).
    DragOutEnded(u64),
    DragOutDone,
    /// History as saved by the History worker (this window's records merged with others').
    HistorySaved(Vec<HistoryRecord>),
    /// Search results of `tab` found missing after an operation (dropped if the tab moved on).
    SearchPruned { tab: u64, generation: u64, gone: Vec<PathBuf> },
}

pub struct Explorer {
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_tab_id: u64,
    pub focus: FocusHandle,
    pub list_focus: FocusHandle,
    pub menu_focus: FocusHandle,
    /// Scroll position of the open menu (long ones scroll; the keyboard keeps its item in view).
    pub menu_scroll: ScrollHandle,
    /// Where each submenu row of the open menu was drawn (the submenu opens beside it).
    pub submenu_rows: Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    /// Where the open submenu was drawn (clicks there don't close the menu).
    pub submenu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub dialog_focus: FocusHandle,
    pub path_input: Entity<InputState>,
    pub editing_path: bool,
    pub completions: Vec<String>,
    pub completion_ix: Option<usize>,
    suppress_path_change: bool,
    pub filter_input: Entity<InputState>,
    suppress_filter_change: bool,
    /// The address box shows the search field instead of the path (kept open while filtering).
    pub search_open: bool,
    pub rename_input: Entity<InputState>,
    pub renaming: Option<Renaming>,
    pub drives: Vec<DriveInfo>,
    drives_loaded: bool,
    /// A drive probe is running (`refresh_drives` waits for it instead of starting another).
    drives_loading: bool,
    /// `refresh_drives` was called during the running probe: probe again when it ends.
    drives_dirty: bool,
    drive_mask: u32,
    last_drive_poll: Instant,
    last_drive_refresh: Instant,
    pub ops: Vec<OpEntry>,
    /// Finished operations' cards (done, cancelled, failed) until they fade or are dismissed.
    pub op_cards: Vec<OpCard>,
    /// The operation cards are folded into a chip in the focused pane's status line.
    pub ops_minimized: bool,
    /// More than two running operations are shown one by one instead of as a summary.
    pub ops_expanded: bool,
    /// Where the floating operation cards were drawn (None: not shown): presses there
    /// mustn't refocus the pane underneath.
    pub ops_overlay: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// When the cards' fade-out timers were last advanced.
    cards_tick: Instant,
    pub menu: Option<Menu>,
    pub modal: Option<Modal>,
    pub announcement: String,
    pub cut_paths: HashSet<PathBuf>,
    type_buffer: String,
    type_time: Instant,
    pub drop_hint: Option<DropHint>,
    hint_next: Option<DropHint>,
    /// The last hint worked out: target, (ctrl, shift, external), `DragSources::id`, result.
    hint_cache: Option<HintCache>,
    /// The folder hovered by a file drag this frame / when the shown hint was made, so
    /// pressing or releasing Ctrl or Shift without moving updates the hint (and the drop).
    hover_next: Option<HoverDrop>,
    hover_shown: Option<HoverDrop>,
    pub resizing: Option<Resize>,
    /// Id of the tab being dragged (set by drag moves, cleared on every press), so a release
    /// outside the window can tear it off into a new window.
    pub tab_drag: Option<u64>,
    /// While a tab dragged out of another Folio window is over one of this window's tab
    /// strips: that pane and the strip position releasing will insert it at.
    pub tab_drop_at: Option<(u64, usize)>,
    /// Where one of this window's tabs, being dragged inside it, would go (a strip position,
    /// a pane's middle or an edge split), shown live and applied when the drag ends.
    pub dock_hint: Option<DockHint>,
    /// Last pointer position (window) of a tab drag, to update the hint when Ctrl changes.
    dock_pointer: Option<Point<Pixels>>,
    /// Panes, splits and which pane is focused. `active` is always the focused pane's tab.
    pub layout: Layout,
    /// List/strip state of the panes that aren't focused (the focused pane's lives in the
    /// fields `list_bounds`, `name_end`, `name_start`, `list_focus_visible`, `tab_scroll`).
    pane_ui: HashMap<u64, workspace::PaneUi>,
    /// Where each pane (body and tab strip) was drawn, for drop targeting.
    pub pane_geom: Rc<RefCell<HashMap<u64, PaneGeom>>>,
    /// Where each splitter's split was drawn, for dragging it.
    pub split_geom: Rc<RefCell<HashMap<u64, Bounds<Pixels>>>>,
    /// A splitter being dragged.
    pub split_drag: Option<u64>,
    /// True while drawing a pane other than the focused one (no live inputs, focus rings,
    /// marquee or rename box there).
    pub drawing_unfocused: bool,
    /// A collection heading being dragged in the sidebar: its id and where it would be
    /// inserted among the shown collections (0..=n), for the drop line.
    collection_drop: Option<(u64, usize)>,
    /// Whether a sidebar collection area handled the current drag move (else the line clears).
    collection_drop_hit: bool,
    /// A collection item being dragged in the sidebar and where it would land: the item
    /// (its collection, index and path) and the target collection and insertion index.
    pin_drop: Option<PinDrop>,
    /// Whether a collection item row handled the current drag move (else the line clears).
    pin_drop_hit: bool,
    /// The window currently showing the drop indicator for a drag that started in this one.
    tab_drop_over: Option<(Entity<Explorer>, (u64, usize))>,
    /// Move keyboard focus into the dialog on the next render (dialogs opened from the ticker).
    pub focus_dialog: bool,
    /// Move keyboard focus to the conflict card's Keep both on the next render.
    pub focus_conflict: bool,
    /// Keep both on the first conflict card (focused when the conflict appears).
    pub conflict_focus: FocusHandle,
    pub list_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Right edge of the Name column in Details (content x): box selection starts beyond it.
    pub name_end: Cell<f32>,
    /// Where name text starts in a Details / List row (content x).
    pub name_start: Cell<f32>,
    /// Set by an item's icon + name on left mouse-down; consumed by the list's mouse-down.
    pub press_on_item: std::rc::Rc<Cell<bool>>,
    /// The file list has keyboard focus (cursor ring shown).
    pub list_focus_visible: Cell<bool>,
    pub tab_scroll: ScrollHandle,
    /// Items in a shell drag started from this window, until that drag ends.
    /// Cleared as soon as the shell drag loop returns, so the next drag-out isn't blocked.
    dragging_out: Option<DragOut>,
    /// See `render_selection`; cleared at the start of each render.
    selection_memo: RefCell<Option<Rc<SelectionMemo>>>,
    /// The sources of the drag being hovered, described once (see `drag_sources`).
    drag_sources: Option<Rc<DragSources>>,
    drag_out_gen: u64,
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
    /// The open PDF of the current preview (its own worker renders pages).
    pub pdf_view: Option<pdf::PdfView>,
    pdf_retired: Vec<pdf::PdfView>,
    preview_trace: Option<preview::Trace>,
    /// Virtual lists for text / table / hex previews (pane and Peek scroll separately).
    pub pane_list_scroll: UniformListScrollHandle,
    pub peek_list_scroll: UniformListScrollHandle,
    pub pane_pdf_scroll: ScrollHandle,
    /// Peek image zoom: `None` fits the image; otherwise zoom factor and image offset.
    pub peek_zoom: Option<ImageZoom>,
    pub peek_pan: Option<Point<Pixels>>,
    pub peek_image_area: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// A full-resolution decode was requested for this preview key.
    full_image_requested: Option<u64>,
    /// Peek's size set by the user (resized by dragging an edge), kept for later openings.
    pub peek_user_size: Option<Size<Pixels>>,
    /// How long Peek's playback bar stays after showing (from the Peek settings).
    pub peek_fullscreen: bool,
    peek: Option<Peek>,
    next_peek_session: u64,
    /// Hidden Peek window kept for reuse, with its HWND.
    peek_window: Option<(WindowHandle<crate::view::PeekWindow>, isize)>,
    pub peek_focus: FocusHandle,
    pub peek_controls: [FocusHandle; PEEK_CONTROL_COUNT],
    /// A transport slider being dragged, and the position held after release.
    pub peek_scrub: Option<PeekScrub>,
    /// When the shown animated image started, so frames advance from its first paint.
    pub peek_image_epoch: Rc<crate::view::AnimClock>,
    pub peek_scrub_hold: Option<(ScrubTrack, f32, Instant)>,
    /// Volume used for new playback (saved in preferences).
    pub peek_volume: u8,
    /// The user moved Peek, or is resizing it from an edge.
    pub peek_user_moved: bool,
    /// Peek's window already has the size for the current item, so the video may be placed
    /// (placing it earlier showed the next video in the previous video's box, then a jump).
    pub peek_video_placeable: bool,
    /// A video's size read from its file header (preview key, size): known within
    /// milliseconds, so Peek sizes itself before the player has opened the file.
    peek_video_hint: Option<(u64, (u32, u32))>,
    pub peek_resizing: bool,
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
    /// "Find a setting" box on the Settings page.
    pub settings_filter: Entity<InputState>,
    /// Expanded expander cards on the Settings page.
    pub settings_expanded: HashSet<&'static str>,
    /// Where each Settings drop-down was drawn, so its list opens under it.
    pub settings_anchors: Rc<std::cell::RefCell<HashMap<&'static str, Bounds<Pixels>>>>,
    /// Last shown Quickdraw index state (refreshed by the ticker while Settings is open).
    pub settings_index: Option<(String, bool)>,
    pub settings_scroll: ScrollHandle,
    /// The Settings category shown (its section id).
    pub settings_page: &'static str,
    pub collection_input: Entity<InputState>,
    /// The web search dialog's fields.
    pub web_title_input: Entity<InputState>,
    pub web_keyword_input: Entity<InputState>,
    pub web_url_input: Entity<InputState>,
    /// Settings › Quickdraw › Excluded file types: extensions to add.
    pub exclude_ext_input: Entity<InputState>,
    /// Settings › Quickdraw › Excluded file types: narrows the listed types.
    pub exclude_ext_filter: Entity<InputState>,
    /// Settings › Quickdraw › Excluded folder names: names to add.
    pub exclude_name_input: Entity<InputState>,
    /// Settings › Quickdraw › Excluded folder names: narrows the listed names.
    pub exclude_name_filter: Entity<InputState>,
    /// The collection whose folders Settings is editing (0 or a deleted one = the first).
    pub settings_collection: u64,
    pub sidebar_scroll: ScrollHandle,
    /// A collection to scroll into view on the next draw (shown from Quickdraw).
    pub sidebar_reveal: Cell<Option<u64>>,
    /// Whether each local collection folder exists (missing = not checked yet; shares aren't checked).
    pub folder_available: HashMap<PathBuf, bool>,
    /// The folders last checked, so unrelated settings changes don't check again.
    checked_folders: Vec<PathBuf>,
    /// Where the last menu opened (a picker opened from a menu item appears there too).
    menu_anchor: Point<Pixels>,
    _subscriptions: Vec<Subscription>,
    _ticker: Task<()>,
    _listing_receiver: Task<()>,
}

impl Explorer {
    pub fn new(location: Location, select: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_tabs(vec![location], 0, None, select, window, cx)
    }

    /// Opens a window with several tabs (session restore); `select` applies to the active one.
    pub fn with_tabs(
        locations: Vec<Location>,
        active: usize,
        layout: Option<panes::SessionLayout>,
        select: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_input = cx.new(|cx| InputState::new(window, cx).placeholder("Type a path, %VARIABLE% or \\\\server"));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search by name or a pattern like *.pdf; Enter looks in subfolders too"));
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let settings_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a setting"));
        let collection_input = cx.new(|cx| InputState::new(window, cx).placeholder("Collection name"));
        let web_title_input = cx.new(|cx| InputState::new(window, cx).placeholder("YouTube"));
        let web_keyword_input = cx.new(|cx| InputState::new(window, cx).placeholder("youtube"));
        let web_url_input = cx.new(|cx| InputState::new(window, cx).placeholder("https://www.youtube.com/results?search_query={q}"));
        let exclude_ext_input = cx.new(|cx| InputState::new(window, cx).placeholder(".pek, .cfa, …"));
        let exclude_ext_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search excluded types"));
        let exclude_name_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search excluded names"));
        let exclude_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("node_modules, .git, …"));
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
            subscribe_input(&settings_filter, Self::on_settings_filter_event, cx),
            subscribe_input(&collection_input, Self::on_collection_input_event, cx),
            subscribe_input(&web_title_input, Self::on_web_input_event, cx),
            subscribe_input(&web_keyword_input, Self::on_web_input_event, cx),
            subscribe_input(&web_url_input, Self::on_web_input_event, cx),
            subscribe_input(&exclude_ext_input, Self::on_exclude_ext_input_event, cx),
            subscribe_input(&exclude_name_input, Self::on_exclude_name_input_event, cx),
            subscribe_input(&exclude_ext_filter, Self::on_pill_search_event, cx),
            subscribe_input(&exclude_name_filter, Self::on_pill_search_event, cx),
            cx.observe_global::<Prefs>(Self::on_prefs_changed),
            // Follow Windows' light / dark setting when the theme is "System".
            cx.observe_window_appearance(window, |_, window, cx| {
                if cx.global::<Prefs>().theme == ThemePref::System {
                    crate::apply_theme(ThemePref::System, Some(window), cx);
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
        if fs::cached_quick_access_folders().is_none() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                fs::quick_access_folders();
                let _ = tx.send(Msg::QuickAccessReady);
            });
        }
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
            menu_scroll: ScrollHandle::new(),
            submenu_rows: Rc::default(),
            submenu_bounds: Rc::default(),
            dialog_focus: cx.focus_handle(),
            path_input,
            editing_path: false,
            completions: Vec::new(),
            completion_ix: None,
            suppress_path_change: false,
            filter_input,
            search_open: false,
            suppress_filter_change: false,
            rename_input,
            renaming: None,
            drives: Vec::new(),
            drives_loaded: false,
            drives_loading: false,
            drives_dirty: false,
            drive_mask: win::logical_drive_mask(),
            last_drive_poll: Instant::now(),
            last_drive_refresh: Instant::now(),
            ops: Vec::new(),
            op_cards: Vec::new(),
            ops_minimized: false,
            ops_expanded: false,
            ops_overlay: Rc::new(Cell::new(None)),
            cards_tick: Instant::now(),
            menu: None,
            modal: None,
            announcement: String::new(),
            cut_paths: HashSet::new(),
            type_buffer: String::new(),
            type_time: Instant::now(),
            drop_hint: None,
            hint_next: None,
            hint_cache: None,
            hover_next: None,
            hover_shown: None,
            resizing: None,
            tab_drag: None,
            tab_drop_at: None,
            dock_hint: None,
            dock_pointer: None,
            layout: Layout::single(Vec::new(), 0),
            pane_ui: HashMap::new(),
            pane_geom: Rc::default(),
            split_geom: Rc::default(),
            split_drag: None,
            drawing_unfocused: false,
            collection_drop: None,
            collection_drop_hit: false,
            pin_drop: None,
            pin_drop_hit: false,
            tab_drop_over: None,
            focus_dialog: false,
            focus_conflict: false,
            conflict_focus: cx.focus_handle(),
            list_bounds: Rc::new(Cell::new(Bounds::default())),
            name_end: Cell::new(400.),
            name_start: Cell::new(16.),
            press_on_item: Default::default(),
            list_focus_visible: Cell::new(false),
            tab_scroll: ScrollHandle::new(),
            dragging_out: None,
            selection_memo: RefCell::new(None),
            drag_sources: None,
            drag_out_gen: 0,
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
            pdf_view: None,
            pdf_retired: Vec::new(),
            preview_trace: None,
            pane_list_scroll: UniformListScrollHandle::new(),
            peek_list_scroll: UniformListScrollHandle::new(),
            pane_pdf_scroll: ScrollHandle::new(),
            peek_zoom: None,
            peek_pan: None,
            peek_image_area: Rc::new(Cell::new(None)),
            full_image_requested: None,
            peek_user_size: {
                let p = cx.global::<Prefs>();
                p.peek_size.filter(|_| p.peek_remember_size).map(|(w, h)| size(px(w), px(h)))
            },
            peek_fullscreen: false,
            peek: None,
            next_peek_session: 1,
            peek_window: None,
            peek_focus: cx.focus_handle(),
            peek_controls: std::array::from_fn(|_| cx.focus_handle()),
            peek_scrub: None,
            peek_image_epoch: Rc::new(crate::view::AnimClock::default()),
            peek_scrub_hold: None,
            peek_volume: cx.global::<Prefs>().peek_volume.min(100),
            peek_user_moved: false,
            peek_video_placeable: false,
            peek_video_hint: None,
            peek_resizing: false,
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
            settings_filter,
            settings_expanded: HashSet::new(),
            settings_anchors: Rc::default(),
            settings_index: None,
            settings_scroll: ScrollHandle::new(),
            settings_page: "general",
            collection_input,
            web_title_input,
            web_keyword_input,
            web_url_input,
            exclude_ext_input,
            exclude_ext_filter,
            exclude_name_input,
            exclude_name_filter,
            settings_collection: 0,
            sidebar_scroll: ScrollHandle::new(),
            sidebar_reveal: Cell::new(None),
            folder_available: HashMap::new(),
            checked_folders: Vec::new(),
            menu_anchor: Point::default(),
            _subscriptions: subscriptions,
            _ticker: ticker,
            _listing_receiver: listing_receiver,
        };
        this.refresh_drives();
        this.check_collection_folders(false, cx);
        let active = active.min(locations.len().saturating_sub(1));
        for (i, loc) in locations.into_iter().enumerate() {
            this.open_tab(loc, if i == active { select.clone() } else { None }, cx);
        }
        if this.tabs.is_empty() {
            this.open_tab(Location::ThisPc, None, cx);
        }
        this.active = active.min(this.tabs.len() - 1);
        let ids: Vec<u64> = this.tabs.iter().map(|t| t.id).collect();
        this.layout = layout
            .and_then(|s| Layout::from_session(&ids, &s))
            .unwrap_or_else(|| Layout::single(ids.clone(), ids[this.active]));
        // The session's active tab wins over the saved focused pane if they disagree.
        this.layout.activate(ids[this.active]);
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

    pub fn running_ops(&self) -> usize {
        self.ops.len()
    }

    /// Saves what a normal close would (session, placement) before the process exits
    /// without closing its windows (restart to update).
    pub fn prepare_for_exit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_peek_window(cx);
        self.save_session(cx);
        self.save_placement(window, cx);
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
                e.op.cancel();
            }
            this.close_when_idle = true;
            this.announce("Cancelling operations, then closing…");
            cx.notify();
        });
        self.open_modal(
            Modal::Confirm {
                title: "Operations are still running".into(),
                cancel: "Keep open".into(),
                detail: None,
                message: format!(
                    "{running} file operation{} still running in this window{}. Closing cancels {}; items already finished stay where they are.",
                    if running == 1 { " is" } else { "s are" },
                    match self.ops.as_slice() {
                        [e] => format!(" ({}, {}%)", e.op.label(), (e.status.fraction() * 100.0) as u32),
                        _ => String::new(),
                    },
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
        // Pane by pane, so the flat list (all older versions read) keeps every tab.
        let mut order = self.layout.ordered_tabs();
        for t in &self.tabs {
            if !order.contains(&t.id) {
                order.push(t.id);
            }
        }
        let locations: Vec<Location> = order.iter().filter_map(|id| self.tab_ix(*id)).map(|ix| self.tabs[ix].location.clone()).collect();
        let active = order.iter().position(|&id| id == self.tab().id).unwrap_or(0);
        let layout = self.layout.to_session().filter(|_| locations.len() == self.layout.ordered_tabs().len());
        let mut probe = cx.global::<Prefs>().clone();
        probe.set_session_layout(&locations, active, layout.clone());
        let prefs = cx.global::<Prefs>();
        if probe.session == prefs.session
            && probe.session_active == prefs.session_active
            && probe.session_layout == prefs.session_layout
            && prefs.session_tabs.is_empty()
        {
            return;
        }
        cx.update_global::<Prefs, _>(|p, _| p.set_session_layout(&locations, active, layout));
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

    // ---- background messages ---------------------------------------------------------

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.icons.borrow_mut().pump(window, cx);
        if let Some(peek_window) = self.peek.as_ref().and_then(|peek| peek.window) {
            let _ = peek_window.update(cx, |_, window, cx| {
                if self.tick_peek(window, cx) { window.refresh(); }
            });
        }
        self.tick_explorer(window, cx, changed);
        if self.tab().location == Location::Settings {
            let index = crate::launcher::index_summary(cx);
            if index != self.settings_index {
                self.settings_index = index;
                cx.notify();
            }
        }
    }

    /// Copies the playback thread's latest status; true when it changed.
    /// While the transport is hidden a position-only change isn't drawn anywhere, so it
    /// doesn't count (a playing video would otherwise redraw Peek every poll).
    pub fn sync_peek_media_status(&mut self, transport_visible: bool) -> bool {
        let Some(status) = self.peek_playback.as_ref().map(|playback| playback.status()) else { return false };
        if status == self.peek_media_status {
            return false;
        }
        let position_only = media::Status { position: self.peek_media_status.position, ..status.clone() } == self.peek_media_status;
        self.peek_media_status = status;
        !(position_only && !transport_visible)
    }

    /// Whether the transport bar is on screen (hover, its linger/grace time, a drag, or
    /// keyboard focus inside it).
    fn peek_transport_visible(&self, window: &Window) -> bool {
        self.peek_transport_hovered || self.peek_transport_until.is_some() || self.peek_scrub.is_some()
            || (window.last_input_was_keyboard()
                && self.peek_controls[PEEK_HEADER_CONTROLS..].iter().any(|control| control.is_focused(window)))
    }

    fn tick_peek(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let mut changed = false;
        // The native video child can receive pointer messages instead of GPUI.
        let (header_hovered, transport_hovered) = self.peek_bounds.get().filter(|_| self.peek.is_some())
            .map_or((false, false), |bounds| {
                let (header, transport) = peek_control_regions(bounds);
                (win::pointer_over_client(window, header), win::pointer_over_client(window, transport))
            });
        if self.peek_transport_hovered && !transport_hovered {
            // Hysteresis: leaving the bar keeps it a moment (never shortens the start grace).
            let linger = Instant::now() + PEEK_TRANSPORT_LINGER;
            self.peek_transport_until = Some(self.peek_transport_until.map_or(linger, |until| until.max(linger)));
        }
        if (header_hovered, transport_hovered) != (self.peek_header_hovered, self.peek_transport_hovered) {
            self.peek_header_hovered = header_hovered;
            self.peek_transport_hovered = transport_hovered;
            changed = true;
        }
        if self.peek_transport_until.is_some_and(|until| Instant::now() >= until) {
            self.peek_transport_until = None;
            changed = true;
        }
        // A drag released outside every window (no mouse-up reached Peek).
        if self.peek_scrub.is_some() && !win::left_button_down() {
            if let Some(scrub) = &self.peek_scrub {
                let (track, fraction) = (scrub.track, scrub.fraction);
                self.scrub_peek(track, fraction, true);
                if track == ScrubTrack::Volume {
                    self.set_peek_volume(self.peek_volume, true, cx);
                }
            }
            changed = true;
        }
        if self.peek_scrub_hold.is_some_and(|(_, _, until)| Instant::now() >= until) {
            self.peek_scrub_hold = None;
            changed = true;
        }
        if self.peek_resizing && !win::left_button_down() {
            self.peek_resizing = false;
        }
        let transport_visible = self.peek_transport_visible(window);
        changed |= self.sync_peek_media_status(transport_visible);
        if self.peek.is_some() && !window.last_input_was_keyboard() {
            let hidden_header_focus = !header_hovered
                && self.peek_controls[..PEEK_HEADER_CONTROLS].iter().any(|control| control.is_focused(window));
            let hidden_transport_focus = !transport_hovered && self.peek_transport_until.is_none() && self.peek_scrub.is_none()
                && self.peek_controls[PEEK_HEADER_CONTROLS..].iter().any(|control| control.is_focused(window));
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
        let mut conflict_note = false;
        for (i, entry) in self.ops.iter_mut().enumerate() {
            entry.status = entry.op.snapshot();
            changed = true;
            // The conflict the card shows: not one just answered (the worker may not have
            // taken the answer yet), announced once when it appears.
            let shown = entry.status.conflict.as_ref().map(|c| (c.source.clone(), c.target.clone()));
            match (&shown, &entry.answered) {
                (Some((s, t)), Some((as_, at, when))) if s == as_ && t == at && when.elapsed() < Duration::from_secs(1) => {
                    entry.status.conflict = None;
                }
                _ => {
                    entry.answered = None;
                    if shown.is_some() && shown != entry.announced_conflict {
                        entry.announced_conflict = shown.clone();
                        entry.apply_all = false;
                        conflict_note = true;
                    }
                }
            }
            let quarter = (entry.status.fraction() * 4.0) as u8;
            if quarter > entry.announced && quarter < 4 && !entry.status.preparing {
                entry.announced = quarter;
                progress_note = Some(format!("{}: {}%", entry.op.label(), quarter as u32 * 25));
            }
            if entry.status.finished {
                finished.push(i);
            }
        }
        if let Some(note) = progress_note {
            self.announce(note);
        }
        // Finished operations leave the progress area at once (History keeps their details).
        for &i in &finished {
            self.on_op_finished(i, cx);
        }
        if !finished.is_empty() {
            self.ops.retain(|e| !e.status.finished);
        }
        if self.close_when_idle && self.running_ops() == 0 {
            self.close_when_idle = false;
            self.close_confirmed = true;
            self.save_session(cx);
            self.save_placement(window, cx);
            window.remove_window();
            return;
        }
        // A conflict waits on the operation's card: bring the cards back if they were folded away.
        if conflict_note {
            self.ops_minimized = false;
            // Its card must be drawn, and keyboard focus goes to its default button (Keep both).
            self.ops_expanded = self.ops.len() > 2;
            self.focus_conflict = true;
            self.announce("An item with the same name already exists. Choose Replace, Skip or Keep both on the operation card.");
            changed = true;
        }
        // Finished cards fade out on their own (not while hovered or needing attention).
        let delta = now.duration_since(self.cards_tick);
        self.cards_tick = now;
        if !self.op_cards.is_empty() {
            for card in &mut self.op_cards {
                if let (Some(left), false) = (card.left, card.hovered) {
                    card.left = Some(left.saturating_sub(delta));
                }
            }
            self.op_cards.retain(|c| c.left != Some(Duration::ZERO));
            changed = true;
        }
        if self.ops.len() <= 2 {
            self.ops_expanded = false;
        }
        if self.ops.is_empty() && self.op_cards.is_empty() {
            self.ops_minimized = false;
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
                Err(e) => self.announce(e),
            },
            Msg::Preview { key, content } => {
                let Some(p) = &mut self.preview else { return };
                if p.key != key {
                    return;
                }
                if let Some(trace) = &self.preview_trace {
                    trace.mark(match &content {
                        PreviewContent::ImagePending { .. } => "header shown",
                        PreviewContent::Image { full: true, .. } => "full image shown",
                        _ => "content shown",
                    });
                }
                match content {
                    PreviewContent::PdfFound => {
                        let cancel = p.cancel.clone();
                        let path = p.entry.path.clone();
                        self.open_pdf(key, path, cancel);
                    }
                    // A late header can't replace pixels already shown.
                    PreviewContent::ImagePending { .. } if matches!(p.content, PreviewContent::Image { .. }) => {}
                    // A cancelled / failed full-resolution decode keeps the display-sized image.
                    PreviewContent::Loading | PreviewContent::Thumbnail | PreviewContent::Message(_)
                        if self.full_image_requested == Some(key) && matches!(p.content, PreviewContent::Image { .. }) => {}
                    content => p.content = content,
                }
            }
            Msg::Pdf { key, reply } => {
                let Some(p) = self.preview.as_mut().filter(|p| p.key == key) else { return };
                match reply {
                    pdf::Reply::Opened(info) => {
                        if let Some(trace) = &self.preview_trace {
                            trace.mark("pdf opened");
                        }
                        p.content = PreviewContent::Pdf(info);
                    }
                    pdf::Reply::Failed(message) => p.content = PreviewContent::Message(message),
                    pdf::Reply::Page { page, width, image } => {
                        if let Some(view) = self.pdf_view.as_mut().filter(|v| v.key == key) {
                            view.page_rendered(page, width, image, window, cx);
                        }
                    }
                }
            }
            Msg::RestoreDone { results, receiver } => self.finish_restore(results, receiver, cx),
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
                self.drives_loading = false;
                let first = !self.drives_loaded;
                let (roots_changed, shown_changed) = drives_changed(&self.drives, &drives);
                self.drives = drives;
                self.drives_loaded = true;
                self.last_drive_refresh = Instant::now();
                if self.drives_dirty {
                    // A refresh was asked for while this probe ran: probe again.
                    self.refresh_drives();
                }
                if !first && !shown_changed {
                    // Nothing This PC shows changed (the 20 s poll, usually).
                    return;
                }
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
                // A drive came or went (or (dis)connected): collection folders on it may have
                // too. Free space alone changing doesn't call for re-checking them.
                if first || roots_changed {
                    self.check_collection_folders(true, cx);
                }
            }
            Msg::FolderStatus(list) => {
                self.folder_available.extend(list);
                cx.notify();
            }
            Msg::QuickAccessReady => cx.notify(),
            Msg::FsChanged(dirs) => {
                let now = Instant::now();
                for d in dirs {
                    self.pending_changes.entry(d).and_modify(|(_, last)| *last = now).or_insert((now, now));
                }
            }
            Msg::Announce(text) => self.announce(text),
            Msg::RetryReady { kind, dest, items, receiver } => {
                if items.is_empty() {
                    self.announce("Nothing left to retry.");
                } else {
                    self.start_op_ex(kind, items, dest, None, true, Some(receiver), cx);
                }
            }
            Msg::PropsRows { key, rows, needs_stats } => {
                if let Some(Modal::Properties(info)) = &mut self.modal {
                    if info.key == key {
                        info.rows = rows;
                        info.needs_stats = needs_stats;
                    }
                }
            }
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
            Msg::DragOutEnded(generation) => {
                if self.dragging_out.as_ref().is_some_and(|out| out.generation == generation) {
                    self.dragging_out = None;
                }
            }
            Msg::DragOutDone => {
                let ix = self.active;
                self.reload_tab(ix, true, cx);
            }
            Msg::HistorySaved(saved) => {
                // Keep anything recorded here since that save was queued.
                self.history = merge_history(&self.history, saved);
            }
            Msg::SearchPruned { tab, generation, gone } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.generation == generation) {
                    let gone: HashSet<PathBuf> = gone.into_iter().collect();
                    t.all.retain(|e| !gone.contains(&e.path));
                    t.refilter();
                    cx.notify();
                }
            }
        }
    }

    /// Re-reads the drive list on a worker thread. While a probe is still running another
    /// isn't started (a dead network drive can keep one busy); it's re-run once it ends.
    pub fn refresh_drives(&mut self) {
        if self.drives_loading {
            self.drives_dirty = true;
            return;
        }
        self.drives_loading = true;
        self.drives_dirty = false;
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
        // Collections may have been collapsed, hidden or deleted (here or in another window).
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        self.check_collection_folders(false, cx);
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
        let pane = self.layout.focused;
        self.layout.insert(pane, id, None);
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
        let width = f32::from(self.list_bounds.get().size.width).max(300.);
        if self.tab().location == Location::ThisPc {
            return Grid::tiles(width);
        }
        Grid::new(self.tab().mode, width)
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


    // ---- tabs -----------------------------------------------------------------------------

    /// Ctrl+T / +: opens the configured new-tab location.
    pub fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        let location = match &self.prefs(cx).new_tab {
            NewTabTarget::CurrentFolder => match &self.tab().location {
                Location::Search { root, .. } => Location::Dir(root.clone()),
                Location::Settings => Location::home(),
                other => other.clone(),
            },
            NewTabTarget::Home => Location::home(),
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
        let id = self.tabs[active].id;
        self.layout.activate(id);
        self.save_session(cx);
        self.announce(format!("Opened {title} in a background tab"));
        cx.notify();
    }

    /// Copies a tab: location, history, filter, selection and scroll.
    pub fn duplicate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.tabs.get(ix) else { return };
        let closed = self.snapshot_tab(src);
        let id = src.id;
        let pane = self.layout.pane_of(id).unwrap_or(self.layout.focused);
        let at = self.layout.pane(pane).and_then(|p| p.position(id)).map(|i| i + 1);
        self.restore_closed(closed, pane, at, window, cx);
        self.announce("Duplicated tab");
    }

    fn snapshot_tab(&self, t: &Tab) -> ClosedTab {
        let entry = t.history_entry();
        ClosedTab { location: t.location.clone(), back: t.back.clone(), forward: t.forward.clone(), filter: t.filter.clone(), view: entry.view, cache: entry.cache }
    }

    /// Opens a tab from a snapshot at position `at`, with its history, filter, selection and
    /// scroll (and cached search results).
    fn restore_closed(&mut self, c: ClosedTab, pane: u64, at: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let filter = c.filter.clone();
        let ix = self.create_tab(c, cx);
        let id = self.tabs[ix].id;
        self.layout.insert(pane, id, at);
        let prev = self.layout.focused;
        self.layout.activate(id);
        self.sync_focus(prev, window, cx);
        self.renaming = None;
        self.editing_path = false;
        self.set_filter_text(&filter, window, cx);
        self.scroll_strip_to_active();
        window.focus(&self.list_focus, cx);
        self.save_session(cx);
        cx.notify();
    }

    /// Adds a tab from a snapshot (history, filter, selection, scroll, cached search results)
    /// that isn't in any pane yet, and returns its index.
    fn create_tab(&mut self, c: ClosedTab, cx: &mut Context<Self>) -> usize {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut tab = Tab::new(id, c.location);
        tab.back = c.back;
        tab.forward = c.forward;
        self.tabs.push(tab);
        let at = self.tabs.len() - 1;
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
        at
    }

    /// Moves the tab at strip position `from` of `pane` to position `to` (drag to reorder,
    /// Ctrl+Shift+PageUp / PageDown).
    pub fn move_tab(&mut self, pane: u64, from: usize, to: usize, cx: &mut Context<Self>) {
        if !self.layout.reorder(pane, from, to) {
            return;
        }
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
        // Only the tabs of the same pane: other panes keep theirs.
        let strip = self.layout.pane_of(keep_id).and_then(|p| self.layout.pane(p)).map(|p| p.tabs.clone()).unwrap_or_default();
        let at = strip.iter().position(|&t| t == keep_id).unwrap_or(0);
        let victims: Vec<u64> =
            strip.iter().enumerate().filter(|(i, _)| if right_only { *i > at } else { *i != at }).map(|(_, t)| *t).collect();
        for id in victims {
            if let Some(ix) = self.tabs.iter().position(|t| t.id == id) {
                self.close_tab_at(ix, window, cx);
            }
        }
        if let Some(ix) = self.tabs.iter().position(|t| t.id == keep_id) {
            self.activate_tab(ix, window, cx);
        }
    }

    /// Ctrl+1…9: the `n`th tab of the focused pane (`usize::MAX`: its last).
    pub fn activate_tab_number(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        let strip = self.layout.focused_pane().tabs.clone();
        let Some(last) = strip.len().checked_sub(1) else { return };
        let id = strip[if n == usize::MAX { last } else { n.min(last) }];
        if let Some(ix) = self.tab_ix(id) {
            self.activate_tab(ix, window, cx);
        }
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
        self.open_tab_selecting(location, None, window, cx);
    }

    /// Opens `location` in a new, active tab, optionally selecting an item in it.
    pub fn open_tab_selecting(&mut self, location: Location, select: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        self.editing_path = false;
        self.marquee = None;
        self.open_tab(location, select, cx);
        self.save_session(cx);
        self.set_filter_text("", window, cx);
        self.scroll_strip_to_active();
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// The tab already showing `location` (folders compared case-insensitively), active tab first.
    pub fn tab_showing(&self, location: &Location) -> Option<usize> {
        let shows = |t: &Tab| match (&t.location, location) {
            (Location::Dir(a), Location::Dir(b)) => fs::same_path_lexical(a, b),
            (a, b) => a == b,
        };
        if shows(self.tab()) {
            return Some(self.active);
        }
        self.tabs.iter().position(shows)
    }

    /// Opens a collection folder: switches to the tab in this window already showing it (the
    /// active one stays), otherwise opens it in a new active tab, so no tab loses its location.
    pub fn open_collection_folder(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        match self.tab_showing(&location) {
            Some(ix) => {
                self.activate_tab(ix, window, cx);
                cx.notify();
            }
            None => self.open_tab_at(location, window, cx),
        }
    }

    /// Switches to tab `ix` and, when given, selects `select` in it (reloading the listing).
    pub fn focus_tab_selecting(&mut self, ix: usize, select: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab(ix, window, cx);
        if select.is_some() {
            let location = self.tab().location.clone();
            self.navigate_with(location, select, window, cx);
        }
        self.editing_path = false;
        self.marquee = None;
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
        let snapshot = self.remove_tab(ix, window, cx);
        self.closed_tabs.push(snapshot);
        if self.closed_tabs.len() > 20 {
            self.closed_tabs.remove(0);
        }
        let title = self.tab().location.title();
        self.announce(format!("Closed tab. {title} is active. Ctrl+Shift+T reopens it."));
    }

    /// Removes tab `ix` (never the last one) and returns a snapshot of it.
    fn remove_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> ClosedTab {
        let snapshot = self.snapshot_tab(&self.tabs[ix]);
        let tab = self.tabs.remove(ix);
        tab.cancel.store(true, Ordering::Relaxed);
        if self.active > ix || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        let prev = self.layout.focused;
        self.layout.remove(tab.id);
        self.sync_focus(prev, window, cx);
        self.renaming = None;
        self.editing_path = false;
        self.sync_watches();
        let filter = self.tab().filter.clone();
        self.set_filter_text(&filter, window, cx);
        self.save_session(cx);
        cx.notify();
        snapshot
    }

    /// Another Folio window whose title bar / tab strip is under `screen` (topmost last).
    fn tab_drop_target(&self, screen: Point<Pixels>, cx: &mut Context<Self>) -> Option<(AnyWindowHandle, Entity<Explorer>, (u64, usize))> {
        let me = cx.entity();
        let mut target = None;
        for (handle, entity) in crate::explorer_windows(cx) {
            if entity == me {
                continue;
            }
            let Ok(b) = handle.update(cx, |_, w, _| w.bounds()) else { continue };
            if b.contains(&screen) {
                let local = screen - b.origin;
                let e = entity.read(cx);
                // A pane's tab strip, else (several panes) the title bar: the focused pane's end.
                let at = e.strip_target(local).or_else(|| {
                    (local.y < px(40.)).then(|| (e.layout.focused, e.layout.focused_pane().tabs.len()))
                });
                if let Some(at) = at {
                    target = Some((handle, entity, at));
                }
            }
        }
        target
    }

    /// Whether a tab drag of this window last marked a place for it (the drop is due once
    /// the drag ends).
    pub fn tab_drop_pending(&self) -> bool {
        self.dock_hint.is_some()
    }

    /// Where pane `pane`'s tab strip marks an incoming tab: one from another window, or
    /// (while it's still being dragged) one of this window's own. `true` with it: dropping
    /// there wouldn't move the tab (either side of itself), so the marker is drawn grey.
    pub fn tab_marker_at(&self, pane: u64, cx: &App) -> Option<(usize, bool)> {
        if let Some((p, at)) = self.tab_drop_at {
            return (p == pane).then_some((at, false));
        }
        let hint = self.dock_hint.as_ref().filter(|h| h.pane == pane && h.blocked.is_none() && cx.has_active_drag())?;
        match hint.zone {
            Zone::Strip(at) => Some((at, hint.noop)),
            _ => None,
        }
    }

    /// Shows or hides the drop indicator on the window under a tab being dragged. `position`
    /// is the pointer relative to this window; `None` means the drag is back inside it.
    pub fn update_tab_drop_hint(&mut self, position: Option<Point<Pixels>>, window: &Window, cx: &mut Context<Self>) {
        let hovered = position.and_then(|p| self.tab_drop_target(window.bounds().origin + p, cx)).map(|(_, e, at)| (e, at));
        if hovered == self.tab_drop_over {
            return;
        }
        if let Some((old, _)) = self.tab_drop_over.take() {
            old.update(cx, |e, cx| {
                e.tab_drop_at = None;
                cx.notify();
            });
        }
        if let Some((new, at)) = hovered.clone() {
            new.update(cx, |e, cx| {
                e.tab_drop_at = Some(at);
                cx.notify();
            });
        }
        self.tab_drop_over = hovered;
    }

    /// Called when a dragged tab is released outside this window. If another Folio window's
    /// title bar is under the pointer, the tab joins that window (and this window closes if it
    /// was its only tab). Otherwise the tab moves into a new window placed under the pointer
    /// (`position` is where the drag was released, relative to this window); a window's only
    /// tab then stays put.
    pub fn tear_off_tab(&mut self, id: u64, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tab_ix(id) else { return };
        let here = window.bounds();
        let screen = here.origin + position;
        let target = self.tab_drop_target(screen, cx);
        let only = self.tabs.len() == 1;
        if only && (target.is_none() || self.running_ops() > 0) {
            return;
        }
        if let Some((handle, entity, at)) = target {
            let title;
            let snapshot = if only {
                let s = self.snapshot_tab(&self.tabs[0]);
                title = s.location.title();
                self.save_session(cx);
                self.close_confirmed = true;
                s
            } else {
                let s = self.remove_tab(ix, window, cx);
                title = s.location.title();
                s
            };
            self.announce(format!("Moved {title} to another window"));
            if only {
                window.remove_window();
            }
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, w, cx| {
                    w.activate_window();
                    entity.update(cx, |e, cx| e.receive_tab(snapshot, at, w, cx));
                });
            });
            return;
        }
        let snapshot = self.remove_tab(ix, window, cx);
        self.announce(format!("Moved {} to a new window", snapshot.location.title()));
        let size = if window.is_maximized() { size(px(1200.), px(780.)) } else { here.size };
        // Keep the tab roughly under the pointer: it sits near the new window's top-left.
        let origin = screen - point(px(120.), px(16.));
        let bounds = Bounds::new(origin, size);
        cx.defer(move |cx| crate::open_window_with_tab(snapshot, bounds, cx));
    }

    /// Adds a tab dragged in from another window at index `at`, keeping its history,
    /// filter, selection and scroll.
    pub fn receive_tab(&mut self, c: ClosedTab, (pane, at): (u64, usize), window: &mut Window, cx: &mut Context<Self>) {
        let pane = if self.layout.pane(pane).is_some() { pane } else { self.layout.focused };
        self.restore_closed(c, pane, Some(at), window, cx);
    }

    /// Replaces this (new) window's only tab with a torn-off one, keeping its history,
    /// filter, selection and scroll.
    pub fn adopt_tab(&mut self, c: ClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.focused;
        self.restore_closed(c, pane, Some(0), window, cx);
        let keep = self.tab().id;
        for t in self.tabs.iter().filter(|t| t.id != keep) {
            t.cancel.store(true, Ordering::Relaxed);
        }
        self.tabs.retain(|t| t.id == keep);
        self.active = 0;
        self.layout = Layout::single(vec![keep], keep);
        self.pane_ui.clear();
        self.sync_watches();
        self.save_session(cx);
    }

    pub fn reopen_closed_tab(&mut self, _: &ReopenClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.closed_tabs.pop() {
            Some(c) => {
                let pane = self.layout.focused;
                let title = c.location.title();
                self.restore_closed(c, pane, None, window, cx);
                self.announce(format!("Reopened {title}"));
            }
            None => self.announce("No recently closed tabs"),
        }
    }

    pub fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_at(self.active, window, cx);
    }

    /// Shows tab `ix`, focusing its pane (and ending another pane's maximize if it hid it).
    pub fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.tabs.get(ix).map(|t| t.id) else { return };
        let pane = self.layout.pane_of(id).unwrap_or(self.layout.focused);
        if ix == self.active && pane == self.layout.focused && self.layout.is_visible(pane) {
            return;
        }
        let prev = self.layout.focused;
        let switched_pane = pane != prev;
        self.layout.activate(id);
        self.sync_focus(prev, window, cx);
        self.renaming = None;
        self.editing_path = false;
        let filter = self.tab().filter.clone();
        self.set_filter_text(&filter, window, cx);
        self.scroll_strip_to_active();
        self.marquee = None;
        let strip = &self.layout.focused_pane().tabs;
        let pos = strip.iter().position(|&t| t == id).unwrap_or(0);
        let mut text = format!("Tab {} of {}: {}", pos + 1, strip.len(), self.tab().location.title());
        if switched_pane && self.layout.count() > 1 {
            text = format!("Pane {}. {text}", self.layout.number(pane));
        }
        self.announce(text);
        self.save_session(cx);
        cx.notify();
    }

    /// Ctrl+Tab / Ctrl+Shift+Tab: the next / previous tab of the focused pane.
    fn step_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let strip = self.layout.focused_pane().tabs.clone();
        let n = strip.len();
        let Some(i) = strip.iter().position(|&t| t == self.tab().id) else { return };
        let next = strip[if forward { (i + 1) % n } else { (i + n - 1) % n }];
        if let Some(ix) = self.tab_ix(next) {
            self.activate_tab(ix, window, cx);
        }
    }

    pub fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(true, window, cx);
    }

    pub fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(false, window, cx);
    }

    // ---- selection ----------------------------------------------------------------------------

    pub fn selected_entries(&self) -> Vec<Arc<Entry>> {
        let t = self.tab();
        if t.selected.is_empty() {
            return Vec::new();
        }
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

    /// A click on item `ix` of tab `tab`, which showed `path` when drawn. Ignored when that
    /// tab isn't the focused one by now (a row of another pane whose press didn't focus it,
    /// e.g. with a menu open) or the item is gone; follows the item if a refresh moved it.
    pub fn click_row(&mut self, tab: u64, ix: usize, path: &Path, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tab().resolve_item(tab, ix, path) else { return };
        window.focus(&self.list_focus, cx);
        if self.click_suppressed() {
            return;
        }
        if self.renaming.is_some() {
            self.commit_rename(window, cx);
        }
        let m = ev.modifiers();
        // Committing a rename refreshes the listing; look the item up again.
        let Some(ix) = self.tab().resolve_item(tab, ix, path) else { return };
        let path = path.to_path_buf();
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
    pub fn toggle_item(&mut self, tab: u64, ix: usize, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        // Same checks as `click_row`: only the item drawn, in the tab it was drawn for.
        if self.tab().resolve_item(tab, ix, path).is_none() {
            return;
        }
        window.focus(&self.list_focus, cx);
        let path = path.to_path_buf();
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
    pub fn toggle_all(&mut self, tab: u64, cx: &mut Context<Self>) {
        if self.tab().id != tab {
            return;
        }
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

    /// Whether a press may start box selection: anywhere except an item's icon + name, which
    /// is a drag source and flags `press_on_item` before the list sees the press.
    pub fn marquee_allowed(&self) -> bool {
        !self.press_on_item.replace(false)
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
            .map(|(p, why)| ops::ItemResult { source: p.clone(), target: None, outcome: Outcome::Skipped(why.clone()), source_is_dir: true, holders: Vec::new() })
            .collect();
        if info.skipped_count > results.len() {
            let more = info.skipped_count - results.len();
            results.push(ops::ItemResult { source: PathBuf::from(format!("… and {more} more")), target: None, outcome: Outcome::Skipped(String::new()), source_is_dir: false, holders: Vec::new() });
        }
        let title = format!("{} folder(s) couldn't be searched, so results may be incomplete.", info.skipped_count);
        self.open_modal(Modal::results(title, results, None), window, cx);
    }

    /// Right-click on a sidebar item.
    pub fn sidebar_menu(&self, loc: &Location, kind: SidebarKind, collection: u64, cx: &App) -> Vec<MenuItem> {
        if kind == SidebarKind::Pin {
            if let Location::Dir(p) = loc {
                return self.pin_menu(p.clone(), collection, cx);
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
                items.push(item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(c.clone()), None, cx)));
                items.push(MenuItem::Separator);
                items.push(item("Add to collection…", move |this: &mut Explorer, w, cx| this.open_add_picker(vec![(d.clone(), false)], w, cx)).icon("icons/layers.svg"));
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
        summarize_selection(&self.selected_entries())
    }

    /// The selection (in listing order) and its status text, worked out once per render:
    /// the command bar, status bar, details pane and Properties pane all ask for it.
    /// Handlers that just changed the selection use `selected_entries` instead.
    pub fn render_selection(&self) -> Rc<SelectionMemo> {
        if let Some(memo) = self.selection_memo.borrow().as_ref() {
            return memo.clone();
        }
        let entries = self.selected_entries();
        let summary = summarize_selection(&entries);
        let memo = Rc::new(SelectionMemo { entries, summary });
        *self.selection_memo.borrow_mut() = Some(memo.clone());
        memo
    }

    /// Forgets the memo of `render_selection` (called as each render starts).
    pub fn reset_selection_memo(&self) {
        self.selection_memo.borrow_mut().take();
    }
}

/// The selection as shown this render (see `Explorer::render_selection`).
pub struct SelectionMemo {
    /// Selected entries in listing order.
    pub entries: Vec<Arc<Entry>>,
    pub summary: Option<String>,
}

/// Status bar text for `entries` (the selection, see `Explorer::selection_summary`).
fn summarize_selection(entries: &[Arc<Entry>]) -> Option<String> {
    let mut files = 0;
    let mut folders = 0;
    let mut bytes = 0;
    for entry in entries {
        if entry.is_dir {
            folders += 1;
        } else {
            files += 1;
            bytes += entry.size;
        }
    }
    if files + folders == 0 {
        return None;
    }
    let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    Some(match (files, folders) {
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

impl Explorer {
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
        if !self.list_focus.is_focused(window) || self.list_keys_blocked() {
            return;
        }
        if self.peek.is_some() {
            // The list has focus after picking another item with Peek open: Space still closes it.
            let m = ev.keystroke.modifiers;
            if ev.keystroke.key == "space" && !(m.shift || m.control || m.alt || m.platform || m.function) {
                if !ev.is_held {
                    self.close_peek(window, cx);
                }
                window.prevent_default();
                cx.stop_propagation();
            }
            return;
        }
        let m = ev.keystroke.modifiers;
        if m.control && !m.alt && !m.platform && ev.keystroke.key == "c" {
            // Ctrl+C copies the image (or the path when there's no image); Ctrl+Shift+C the path.
            let image = self.preview.as_ref().is_some_and(|p| matches!(p.content, PreviewContent::Image { .. }));
            if image && !m.shift { self.copy_peek_image() } else { self.copy_peek_path(cx) }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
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
            self.announce("Items in the Recycle Bin can't be opened. Restore them first (right-click → Restore).");
            cx.notify();
            return;
        }
        let dirs: Vec<PathBuf> = entries.iter().filter(|e| e.is_dir).map(|e| e.path.clone()).collect();
        let files: Vec<PathBuf> = entries.iter().filter(|e| !e.is_dir).map(|e| e.path.clone()).collect();
        for f in &files {
            self.launch(f.clone());
        }
        // Opened folders join Windows' Recent items, as in File Explorer (Quickdraw ranks by
        // them). Files are added when they open.
        if !dirs.is_empty() {
            let opened = dirs.clone();
            std::thread::spawn(move || opened.iter().for_each(|d| win::add_to_recent(d)));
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
                    let _ = tx.send(Msg::Announce(format!("Couldn't open \"{name}\": {e}")));
                }
            }
        });
    }

    pub fn open_with(&mut self, path: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = win::open_with(&path) {
                if e != "Cancelled." {
                    let _ = tx.send(Msg::Announce(format!("Open with failed: {e}")));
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
            self.announce("New files can only be created inside a folder.");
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
            Err(e) => self.announce(format!("Couldn't create a text document: {e}")),
        }
        cx.notify();
    }

    /// Paste shortcut: makes a real .lnk for each file on the clipboard (never overwriting).
    pub fn paste_shortcut(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.tab().location.dir().map(Path::to_path_buf) else { return };
        let Some((paths, _)) = win::clipboard_files() else {
            self.announce("There are no files on the clipboard.");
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
            let _ = tx.send(Msg::Announce(text));
        });
    }

    pub fn open_terminal(&mut self, dir: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let text = match shell::open_terminal(&dir) {
                Ok(name) => format!("Opened {name} in {}", dir.display()),
                Err(e) => e,
            };
            let _ = tx.send(Msg::Announce(text));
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
            self.announce("Windows' menu isn't available for drives, shares or Recycle Bin items here.");
            cx.notify();
            return;
        } else if let Some(d) = self.tab().location.dir() {
            shell::MenuTarget::Background(d.to_path_buf())
        } else {
            self.announce("Windows' menu is only available inside a folder.");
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
        let receiver = self.tab().id;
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
            let _ = tx.send(Msg::RestoreDone { results, receiver });
        });
    }

    /// Restores the selected items of a Recycle Bin tab.
    pub fn restore_selected(&mut self) {
        let items: Vec<shell::RecycledItem> = self.selected_entries().iter().filter_map(|e| self.recycled.get(&e.path).cloned()).collect();
        if items.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let receiver = self.tab().id;
        std::thread::spawn(move || {
            let results = items.iter().map(|i| (i.original.clone(), shell::restore_recycled(i))).collect();
            let _ = tx.send(Msg::RestoreDone { results, receiver });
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
        let receiver = self.tab().id;
        let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            let items = items.clone();
            let tx = this.tx.clone();
            std::thread::spawn(move || {
                let errors: Vec<String> =
                    items.iter().filter_map(|i| shell::purge_recycled(i).err().map(|e| format!("{}: {e}", i.original.display()))).collect();
                let text = if errors.is_empty() { "Permanently deleted from the Recycle Bin.".to_string() } else { errors.join("; ") };
                let _ = tx.send(Msg::Announce(text));
            });
            for ix in 0..this.tabs.len() {
                if this.tabs[ix].location == Location::RecycleBin {
                    // Only the tab it was done from starts over; other Recycle Bin tabs keep
                    // their own selection (purged items just drop out of it).
                    if this.tabs[ix].id == receiver {
                        this.tabs[ix].pending_view = Some(ViewState::default());
                    }
                    this.reload_tab(ix, true, cx);
                }
            }
        });
        self.open_modal(
            Modal::Confirm { title: "Delete permanently?".into(), message, confirm: "Delete permanently".into(), cancel: "Cancel".into(), detail: None, danger: true, on_confirm },
            window,
            cx,
        );
    }

    fn finish_restore(&mut self, results: Vec<(PathBuf, Result<PathBuf, String>)>, receiver: u64, cx: &mut Context<Self>) {
        let ok: Vec<PathBuf> = results.iter().filter_map(|(_, r)| r.as_ref().ok().cloned()).collect();
        let failed: Vec<String> = results
            .iter()
            .filter_map(|(o, r)| r.as_ref().err().map(|e| format!("{}: {e}", o.file_name().map(|s| s.to_string_lossy()).unwrap_or_default())))
            .collect();
        let mut text = format!("Restored {} item{}.", ok.len(), if ok.len() == 1 { "" } else { "s" });
        if !failed.is_empty() {
            text.push_str(&format!(" Not restored: {}", failed.join("; ")));
        }
        self.announce(text);
        let parents: Vec<PathBuf> = ok.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
        for ix in 0..self.tabs.len() {
            let hit = match &self.tabs[ix].location {
                Location::RecycleBin => true,
                Location::Dir(d) => parents.iter().any(|p| fs::same_path_lexical(p, d)),
                _ => false,
            };
            if hit {
                // Restored items are selected only in the tab the restore came from (an undo
                // there); other tabs on those folders just refresh, keeping their selection.
                if let Location::Dir(d) = &self.tabs[ix].location
                    && self.tabs[ix].id == receiver
                {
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
        // Compared lexically: resolving links would touch the disk on every navigation, and
        // stall on a dead network share. Network shares aren't tree roots.
        let cur_key = lexical_key(&cur);
        let roots: Vec<PathBuf> =
            fs::cached_quick_access_folders().unwrap_or_default().iter().chain(self.prefs(cx).collections.iter().flat_map(|w| &w.folders)).cloned().chain(self.drives.iter().filter(|d| d.connected).map(|d| d.root.clone())).collect();
        let Some((_, root_key)) = roots
            .into_iter()
            .filter(|r| fs::unc_server(r).is_none())
            .map(|r| {
                let key = lexical_key(&r);
                (r, key)
            })
            .filter(|(_, key)| key_within(&cur_key, key))
            .max_by_key(|(r, _)| r.components().count())
        else {
            return;
        };
        let mut chain: Vec<PathBuf> =
            cur.ancestors().skip(1).take_while(|a| key_within(&lexical_key(a), &root_key)).map(Path::to_path_buf).collect();
        chain.reverse();
        for p in chain {
            self.tree.entry(p).or_default().expanded = true;
        }
        self.refresh_tree(cx);
    }

    /// Everything the sidebar lists, in order (also the keyboard order).
    pub fn sidebar_targets(&self, cx: &App) -> Vec<SidebarTarget> {
        let prefs = cx.global::<Prefs>();
        let mut out = vec![SidebarTarget {
            location: Location::home(), label: "Home".into(), depth: 0, pin: None, collection: 0,
            file: false, hint: None, tree: false, kind: SidebarKind::Home,
        }];
        // Quick access (collapsed: only its heading shows, and the keyboard skips it).
        if prefs.sidebar_quick_open {
            for f in fs::cached_quick_access_folders().unwrap_or_default() {
                let label = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| f.display().to_string());
                out.push(SidebarTarget { location: Location::Dir(f.clone()), label, depth: 0, pin: None, collection: 0, file: false, hint: None, tree: false, kind: SidebarKind::Quick });
            }
            out.push(SidebarTarget { location: Location::RecycleBin, label: "Recycle Bin".into(), depth: 0, pin: None, collection: 0, file: false, hint: None, tree: false, kind: SidebarKind::RecycleBin });
        }
        out.push(SidebarTarget {
            location: Location::ThisPc, label: "This PC".into(), depth: 0, pin: None, collection: 0,
            file: false, hint: None, tree: true, kind: SidebarKind::ThisPc,
        });
        if prefs.sidebar_drives_open {
            for d in &self.drives {
                out.push(SidebarTarget { location: Location::Dir(d.root.clone()), label: d.display_name(), depth: 1, pin: None, collection: 0, file: false, hint: None, tree: d.connected, kind: SidebarKind::Drive });
                self.tree_children(&d.root, 2, &mut out);
            }
        }
        // Each shown collection is its own section (collapsed: only its heading).
        for w in prefs.collections.iter().filter(|w| !w.hidden && !w.collapsed) {
            let hints = name_hints(&w.folders);
            for (i, (pin, hint)) in w.folders.iter().zip(hints).enumerate() {
                let label = pin.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| pin.display().to_string());
                // Pins are shortcuts: they open the folder but don't expand into a tree.
                let file = w.is_file(pin);
                out.push(SidebarTarget { location: Location::Dir(pin.clone()), label, depth: 0, pin: Some(i), collection: w.id, file, hint, tree: false, kind: SidebarKind::Pin });
            }
        }
        out
    }

    pub fn toggle_quick_access(&mut self, cx: &mut Context<Self>) {
        let now = !self.prefs(cx).sidebar_quick_open;
        self.update_prefs(cx, |p| p.sidebar_quick_open = now);
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        self.announce(if now { "Quick access expanded" } else { "Quick access collapsed" });
    }

    pub fn toggle_sidebar_this_pc(&mut self, row: usize, cx: &mut Context<Self>) {
        let now = !self.prefs(cx).sidebar_drives_open;
        self.sidebar_cursor = row;
        self.update_prefs(cx, |p| p.sidebar_drives_open = now);
        self.announce(if now { "This PC expanded" } else { "This PC collapsed" });
    }

    fn tree_children(&self, dir: &Path, depth: usize, out: &mut Vec<SidebarTarget>) {
        let Some(node) = self.tree.get(dir) else { return };
        if !node.expanded || depth > 25 {
            return;
        }
        if let Some(Ok(children)) = &node.children {
            for c in children.iter().take(500) {
                let label = c.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                out.push(SidebarTarget { location: Location::Dir(c.clone()), label, depth, pin: None, collection: 0, file: false, hint: None, tree: true, kind: SidebarKind::Tree });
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
            match (&t.location, t.file) {
                (Location::Dir(p), true) => self.launch(p.clone()),
                _ if t.kind == SidebarKind::Pin => self.open_collection_folder(t.location, window, cx),
                _ => self.navigate(t.location, window, cx),
            }
            window.focus(&self.sidebar_focus, cx);
        }
    }
    pub fn sidebar_expand(&mut self, _: &SidebarExpand, _: &mut Window, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        let Some(t) = targets.get(self.sidebar_cursor) else { return };
        if t.kind == SidebarKind::ThisPc {
            if !self.prefs(cx).sidebar_drives_open {
                self.toggle_sidebar_this_pc(self.sidebar_cursor, cx);
                return;
            }
        } else if let Some(p) = t.location.dir().filter(|_| t.tree) {
            if !self.tree.get(p).is_some_and(|n| n.expanded) {
                self.toggle_tree(p.to_path_buf(), cx);
                return;
            }
        }
        if t.tree && targets.get(self.sidebar_cursor + 1).is_some_and(|next| next.depth > t.depth) {
            self.sidebar_step(1, cx);
        }
    }
    pub fn sidebar_collapse(&mut self, _: &SidebarCollapse, _: &mut Window, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        let Some(t) = targets.get(self.sidebar_cursor) else { return };
        if t.kind == SidebarKind::ThisPc && self.prefs(cx).sidebar_drives_open {
            self.toggle_sidebar_this_pc(self.sidebar_cursor, cx);
            return;
        }
        if let Some(p) = t.location.dir().filter(|_| t.tree) {
            if self.tree.get(p).is_some_and(|n| n.expanded) {
                self.toggle_tree(p.to_path_buf(), cx);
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

    /// Moves (`copy`: copies) a collection item into another collection, at `at` or the end.
    pub fn transfer_pin(&mut self, from: u64, to: u64, path: PathBuf, at: Option<usize>, copy: bool, cx: &mut Context<Self>) {
        let Some(name) = self.prefs(cx).collection(to).map(|w| w.name.clone()) else { return };
        let already = self.prefs(cx).in_collection(to, &path);
        let mut changed = false;
        self.update_prefs(cx, |p| changed = p.transfer_item(from, to, &path, at, copy));
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        let what = folder_label(&path);
        self.announce(match (changed, already, copy) {
            (false, _, _) => format!("{what} is already in {name}"),
            (true, true, _) => format!("Removed {what}; it was already in {name}"),
            (true, false, true) => format!("Copied {what} to {name}"),
            (true, false, false) => format!("Moved {what} to {name}"),
        });
    }

    /// A dragged collection heading is over collection `onto`'s area in the sidebar: it would
    /// be inserted before that collection, or `after` it.
    pub fn collection_drag_over(&mut self, dragged: u64, onto: u64, after: bool, cx: &mut Context<Self>) {
        self.collection_drop_hit = true;
        let Some(pos) = self.shown_collections(cx).position(|w| w.id == onto) else { return };
        let at = pos + usize::from(after);
        if self.collection_drop != Some((dragged, at)) {
            self.collection_drop = Some((dragged, at));
            cx.notify();
        }
    }

    /// After every move of a dragged collection: outside the collection areas, no drop line.
    pub fn collection_drag_moved(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.collection_drop_hit) && self.collection_drop.take().is_some() {
            cx.notify();
        }
    }

    /// Where the sidebar draws the collection drop line (an index among the shown collections),
    /// and whether dropping there would leave the collection where it is (drawn grey).
    pub fn collection_marker_at(&self, cx: &App) -> Option<(usize, bool)> {
        let (dragged, at) = self.collection_drop.filter(|_| cx.has_active_drag())?;
        let from = self.shown_collections(cx).position(|w| w.id == dragged)?;
        Some((at, at == from || at == from + 1))
    }

    /// Whether a collection drag last marked a spot (the drop is due once the drag ends).
    pub fn collection_drop_pending(&self) -> bool {
        self.collection_drop.is_some()
    }

    /// A dragged collection heading was released: moves it to the marked spot, if any.
    pub fn drop_collection(&mut self, cx: &mut Context<Self>) {
        let Some((dragged, at)) = self.collection_drop.take() else { return };
        cx.notify();
        let shown: Vec<u64> = self.shown_collections(cx).map(|w| w.id).collect();
        let list = &self.prefs(cx).collections;
        let index = |id: u64| list.iter().position(|w| w.id == id);
        let Some(from) = index(dragged) else { return };
        // The insertion point in the full list (hidden collections included).
        let ins = match shown.get(at) {
            Some(&before) => index(before),
            None => shown.last().and_then(|&last| index(last)).map(|i| i + 1),
        };
        let Some(ins) = ins else { return };
        self.move_collection(from, if ins > from { ins - 1 } else { ins }, cx);
    }

    /// A dragged collection item is over an item row of collection `to`: it would be inserted at `at`.
    pub fn pin_drag_over(&mut self, drop: PinDrop, cx: &mut Context<Self>) {
        self.pin_drop_hit = true;
        if self.pin_drop.as_ref() != Some(&drop) {
            self.pin_drop = Some(drop);
            cx.notify();
        }
    }

    /// After every move of a dragged collection item: away from the item rows, no drop line.
    pub fn pin_drag_moved(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.pin_drop_hit) && self.pin_drop.take().is_some() {
            cx.notify();
        }
    }

    /// Where the sidebar draws the item drop line: the collection, the insertion index, and
    /// whether dropping there would leave the item where it is (drawn grey).
    pub fn pin_marker_at(&self, cx: &App) -> Option<(u64, usize, bool)> {
        let d = self.pin_drop.as_ref().filter(|_| cx.has_active_drag())?;
        Some((d.to, d.at, d.from == d.to && (d.at == d.ix || d.at == d.ix + 1)))
    }

    /// Whether an item drag last marked a spot (the drop is due once the drag ends).
    pub fn pin_drop_pending(&self) -> bool {
        self.pin_drop.is_some()
    }

    /// A dragged collection item was released: moves it to the marked spot, if any (into
    /// another collection: moved, or copied with Ctrl).
    pub fn drop_pin(&mut self, copy: bool, cx: &mut Context<Self>) {
        let Some(d) = self.pin_drop.take() else { return };
        cx.notify();
        if d.from == d.to {
            self.move_pin(d.to, d.ix, if d.at > d.ix { d.at - 1 } else { d.at }, cx);
        } else {
            self.transfer_pin(d.from, d.to, d.path, Some(d.at), copy, cx);
        }
    }

    /// Moves a folder within a collection (sidebar drag or Alt+Shift+Up / Down).
    pub fn move_pin(&mut self, id: u64, from: usize, to: usize, cx: &mut Context<Self>) {
        let n = self.prefs(cx).collection(id).map_or(0, |w| w.folders.len());
        if from >= n || to >= n || from == to {
            return;
        }
        self.update_prefs(cx, |p| {
            p.move_in_collection(id, from, to);
        });
        if let Some(f) = self.prefs(cx).collection(id).and_then(|w| w.folders.get(to)) {
            let name = folder_label(f);
            self.announce(format!("Moved {name} to position {} of {n}", to + 1));
        }
    }

    fn pin_key_move(&mut self, up: bool, cx: &mut Context<Self>) {
        let targets = self.sidebar_targets(cx);
        let Some((Some(i), id)) = targets.get(self.sidebar_cursor).map(|t| (t.pin, t.collection)) else { return };
        let to = if up { i.checked_sub(1) } else { Some(i + 1) };
        if let Some(to) = to {
            self.move_pin(id, i, to, cx);
            if let Some(pos) = self.sidebar_targets(cx).iter().position(|t| t.collection == id && t.pin == Some(to)) {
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

    /// Ctrl+Shift+B: shows or hides the command bar above the file list.
    pub fn toggle_command_bar(&mut self, _: &ToggleCommandBar, _: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.show_command_bar = !p.show_command_bar);
        let on = self.prefs(cx).show_command_bar;
        self.announce(if on { "Command bar shown" } else { "Command bar hidden" });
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
        // Each opening starts centered and windowed; a size the user dragged is kept.
        self.peek_user_moved = false;
        self.peek_fullscreen = cx.global::<Prefs>().peek_fullscreen;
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
                        this.announce(format!("Couldn't open Peek: {error}"));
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
                    // An image's header arrives within milliseconds; wait briefly for it so
                    // Peek opens at the image's size.
                    let header = started.elapsed() < PEEK_IMAGE_HEADER_WAIT
                        && matches!(this.preview.as_ref().map(|p| &p.content), Some(PreviewContent::ImagePending { dimensions: None }));
                    let video = this.peek_video_size().is_none()
                        && this.peek_playback.as_ref().is_some_and(|playback| playback.waiting_for_video_size());
                    Some(header || video)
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
                peek_debug(|| format!("show {width}x{height}"));
                win::show_peek_hwnd(hwnd);
                let _ = handle.update(cx, |_, window, _| window.refresh());
            }
        }).detach();
    }

    /// Peek's content doesn't know its size yet (image header or video frame size pending).
    pub fn peek_size_pending(&self) -> bool {
        match self.preview.as_ref().map(|p| &p.content) {
            // Loading may still turn out to be an image (sniffed by content).
            None | Some(PreviewContent::Loading) | Some(PreviewContent::ImagePending { dimensions: None }) => true,
            // Until playback starts the size isn't known either (sizing then fell back to 800×450).
            Some(PreviewContent::Media(media::Kind::Video)) => {
                self.peek_video_size().is_none() && self.peek_media_status.error.is_none()
                    && self.peek_playback.as_ref().is_none_or(|p| p.waiting_for_video_size())
            }
            _ => false,
        }
    }

    /// Reads a video's size from its header off the UI thread; it lands straight away (not on
    /// the next tick), since the player itself reports the size within ~100 ms.
    fn probe_video_size(&mut self, key: u64, path: PathBuf, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let size = cx.background_executor().spawn(async move { media::probe_video_size(&path) }).await;
            let Some(size) = size else { return };
            let _ = this.update(cx, |this, cx| {
                if this.preview.as_ref().is_some_and(|p| p.key == key) {
                    peek_debug(|| format!("header video size {}x{}", size.0, size.1));
                    this.peek_video_hint = Some((key, size));
                    cx.notify();
                }
            });
        }).detach();
    }

    /// The current video's display size: the player's, or the header's until the player has
    /// it. When both are known and nearly equal the header's wins, so rounding doesn't cause a
    /// second, one-pixel resize.
    pub fn peek_video_size(&self) -> Option<(u32, u32)> {
        let key = self.preview.as_ref()?.key;
        let hint = self.peek_video_hint.filter(|(k, _)| *k == key).map(|(_, size)| size);
        let near = |a: u32, b: u32| a.abs_diff(b) <= a.max(b) / 100 + 1;
        match (self.peek_media_status.video_size, hint) {
            (Some(player), Some(header)) if near(player.0, header.0) && near(player.1, header.1) => Some(header),
            (player, header) => player.or(header),
        }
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
        if self.peek_controls[PEEK_HEADER_CONTROLS..].iter().any(|control| control.is_focused(window)) {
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

    /// While Peek is open, selecting another single item in the same folder shows that item
    /// in Peek instead of closing it. False when Peek should close (other tab or folder,
    /// several or no items selected, a dialog or menu open).
    fn retarget_peek(&mut self) -> bool {
        let Some(peek) = &self.peek else { return false };
        let tab = self.tab();
        if peek.tab != tab.id || peek.location != tab.location || self.modal.is_some() || self.menu.is_some() {
            return false;
        }
        let Some(entry) = self.single_selected_entry().filter(|e| e.is_real()) else { return false };
        peek_debug(|| format!("retarget -> {}", entry.name));
        self.stop_peek_playback();
        self.peek_scroll = ScrollHandle::new();
        if let Some(peek) = &mut self.peek {
            peek.path = entry.path.clone();
        }
        self.announce(format!("Peek: {}", entry.name));
        true
    }

    pub fn close_peek(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(peek) = self.peek.take() {
            let size = self.peek_user_size.map(|s| (f32::from(s.width), f32::from(s.height)));
            if size.is_some() && cx.global::<Prefs>().peek_remember_size && cx.global::<Prefs>().peek_size != size {
                self.update_prefs(cx, |p| p.peek_size = size);
            }
            // Hide now, before playback stops: a deferred hide let the controls linger for a
            // frame after the video window had already gone. Called from either window, so
            // hide Peek's own HWND rather than the caller's.
            peek_debug(|| "close".into());
            if let Some((_, hwnd)) = self.peek_window {
                win::hide_peek_hwnd(hwnd);
            }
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

    /// After switching items, follows the new video's player closely (rather than on the
    /// 80 ms tick) until its size is known and its picture is up, so Peek resizes and shows it
    /// without lag.
    fn watch_peek_media(&mut self, cx: &mut Context<Self>) {
        let session = self.peek_session();
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_millis(8)).await;
                let more = this.update(cx, |this, cx| {
                    let video = matches!(this.preview.as_ref().map(|p| &p.content), Some(PreviewContent::Media(media::Kind::Video)));
                    if this.peek_session() != session || !video {
                        return false;
                    }
                    if this.sync_peek_media_status(true) {
                        cx.notify();
                    }
                    let status = &this.peek_media_status;
                    let done = this.peek_playback.is_some()
                        && (status.video_shown || status.has_video == Some(false) || status.error.is_some());
                    !done
                }).unwrap_or(false);
                if !more || started.elapsed() > Duration::from_secs(3) {
                    break;
                }
            }
        }).detach();
    }

    fn stop_peek_playback(&mut self) {
        if self.peek_playback.take().is_some() {
            peek_debug(|| "playback stopped".into());
        }
        // Keep the user's audio settings on screen until the next item's player reports them;
        // a plain default showed 100% volume for a moment.
        let previous = &self.peek_media_status;
        self.peek_media_status = media::Status {
            volume: self.peek_volume,
            muted: previous.muted,
            repeating: previous.repeating,
            ..media::Status::default()
        };
        self.peek_transport_until = None;
        self.peek_scrub = None;
        self.peek_scrub_hold = None;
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
        self.start_peek_playback(entry.path.clone(), *kind, window, cx);
        cx.notify();
    }

    fn start_peek_playback(&mut self, path: PathBuf, kind: media::Kind, window: &Window, cx: &App) {
        let p = cx.global::<Prefs>();
        let options = media::Options { autoplay: p.peek_autoplay, muted: p.peek_muted, repeat: p.peek_repeat, volume: self.peek_volume };
        let result = media::Playback::start(path, kind, window, options);
        self.stop_peek_playback();
        match result {
            Ok(playback) => {
                peek_debug(|| "playback started".into());
                self.peek_playback = Some(playback);
            }
            Err(error) => self.peek_media_status.error = Some(error),
        }
    }

    pub fn seek_peek(&self, seconds: f64) {
        if let Some(playback) = &self.peek_playback {
            playback.send(media::Command::Seek(seconds));
        }
    }

    /// Sets playback volume; `save` also stores it for later playback (not on every drag step).
    pub fn set_peek_volume(&mut self, volume: u8, save: bool, cx: &mut App) {
        let volume = volume.min(100);
        if let Some(playback) = &self.peek_playback {
            playback.send(media::Command::Volume(volume));
        }
        self.peek_volume = volume;
        if save && cx.global::<Prefs>().peek_volume != volume {
            cx.update_global::<Prefs, _>(|p, _| p.peek_volume = volume);
            cx.global::<Prefs>().save();
        }
    }

    /// Starts dragging a transport slider at `fraction` (0–1).
    pub fn start_peek_scrub(&mut self, track: ScrubTrack, fraction: f32, cx: &mut App) {
        self.peek_scrub = Some(PeekScrub { track, fraction, last_sent: Instant::now() });
        self.peek_scrub_hold = None;
        self.apply_peek_scrub(track, fraction, false, cx);
    }

    /// Moves (or releases) a slider drag: seeks at most every [`PEEK_SCRUB_INTERVAL`], always
    /// on release, then holds the released position for [`PEEK_SCRUB_HOLD`].
    pub fn scrub_peek(&mut self, track: ScrubTrack, fraction: f32, release: bool) {
        let now = Instant::now();
        let Some(scrub) = self.peek_scrub.as_mut().filter(|scrub| scrub.track == track) else { return };
        scrub.fraction = fraction.clamp(0., 1.);
        let due = scrub_due(scrub.last_sent, now, release);
        if due {
            scrub.last_sent = now;
        }
        if release {
            self.peek_scrub = None;
            self.peek_scrub_hold = Some((track, fraction, now + PEEK_SCRUB_HOLD));
        }
        if due {
            self.send_peek_scrub(track, fraction);
        }
    }

    fn apply_peek_scrub(&mut self, track: ScrubTrack, fraction: f32, save: bool, cx: &mut App) {
        match track {
            ScrubTrack::Position => self.send_peek_scrub(track, fraction),
            ScrubTrack::Volume => self.set_peek_volume((fraction * 100.).round() as u8, save, cx),
        }
    }

    fn send_peek_scrub(&mut self, track: ScrubTrack, fraction: f32) {
        let fraction = fraction.clamp(0., 1.);
        match track {
            ScrubTrack::Position => self.seek_peek(f64::from(fraction) * self.peek_media_status.duration),
            ScrubTrack::Volume => {
                let volume = (fraction * 100.).round() as u8;
                self.peek_volume = volume;
                if let Some(playback) = &self.peek_playback {
                    playback.send(media::Command::Volume(volume));
                }
            }
        }
    }

    /// The slider value to draw: the drag or held release position, else the player's.
    pub fn peek_track_fraction(&self, track: ScrubTrack, actual: f32) -> f32 {
        match (&self.peek_scrub, self.peek_scrub_hold) {
            (Some(scrub), _) if scrub.track == track => scrub.fraction,
            (_, Some((held, fraction, _))) if held == track => fraction,
            _ => actual,
        }
    }

    pub fn toggle_peek_fullscreen(&mut self, cx: &mut Context<Self>) {
        self.peek_fullscreen = !self.peek_fullscreen;
        self.announce(if self.peek_fullscreen { "Full screen" } else { "Exited full screen" });
        cx.notify();
    }

    pub fn copy_peek_path(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.peek_index() else { return };
        let path = self.tab().entries[index].path.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(format!("\"{}\"", path.display())));
        self.announce("Copied path");
        cx.notify();
    }

    pub fn open_peek_with(&mut self) {
        if let Some(index) = self.peek_index() {
            let path = self.tab().entries[index].path.clone();
            self.open_with(path);
        }
    }

    /// Copies the previewed image as a bitmap; decoding and clipboard work run off the UI thread.
    pub fn copy_peek_image(&mut self) {
        let Some(Preview { entry, content: PreviewContent::Image { .. }, .. }) = &self.preview else { return };
        let (path, tx) = (entry.path.clone(), self.tx.clone());
        self.announce("Copying image…");
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let bytes = std::fs::metadata(&path).ok().filter(|m| m.len() <= COPY_IMAGE_MAX_BYTES).and_then(|_| std::fs::read(&path).ok());
            let message = match bytes.and_then(|bytes| decode_preview_image(&bytes, None, &cancel).ok())
                .or_else(|| wic::decode(&path, None, false, &cancel))
                .ok_or_else(|| "the image couldn't be decoded".to_string())
                .and_then(|decoded| win::set_clipboard_image(&decoded.image))
            {
                Ok(()) => "Copied image".to_string(),
                Err(e) => format!("Couldn't copy the image: {e}"),
            };
            let _ = tx.send(Msg::Announce(message));
        });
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
            "escape" if !m.shift && self.peek_fullscreen => self.toggle_peek_fullscreen(cx),
            "space" | "escape" if !m.shift => {
                if !ev.is_held {
                    self.close_peek(window, cx);
                }
            }
            "f" | "f11" if !m.shift && !ev.is_held => self.toggle_peek_fullscreen(cx),
            "f5" if !m.shift && !ev.is_held => self.reload_preview(cx),
            "0" | "1" | "-" | "=" | "+" if self.preview.as_ref().is_some_and(|p| matches!(p.content, PreviewContent::Image { .. })) => {
                let target = match ev.keystroke.key.as_str() {
                    "0" => ZoomTarget::Fit,
                    "1" => ZoomTarget::Actual,
                    "-" => ZoomTarget::Step(-1.),
                    _ => ZoomTarget::Step(1.),
                };
                self.zoom_peek_image(target, None, window.scale_factor(), cx);
            }
            "up" | "down" if !m.shift => self.step_peek(ev.keystroke.key == "down", window, cx),
            "left" | "right" if !m.shift && self.peek_media_status.ready => {
                let forward = ev.keystroke.key == "right";
                if self.peek_controls[PEEK_VOLUME_CONTROL].is_focused(window) {
                    let offset = if forward { 5 } else { -5 };
                    self.set_peek_volume((i16::from(self.peek_media_status.volume) + offset).clamp(0, 100) as u8, true, cx);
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
                // Text and hex views are virtual lists with their own scroll state.
                let list = self.preview.as_ref().is_some_and(|p| matches!(p.content, PreviewContent::Text(_) | PreviewContent::Hex { .. }));
                let scroll = if list { self.peek_list_scroll.0.borrow().base_handle.clone() } else { self.peek_scroll.clone() };
                let mut offset = scroll.offset();
                let page = scroll.bounds().size.height * 0.9;
                offset.y += if ev.keystroke.key == "pageup" { page } else { -page };
                scroll.set_offset(offset);
                cx.notify();
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    /// Header: previous, next, reload, copy path, copy image, open with, full screen, open,
    /// close. Transport: play, repeat, mute, volume.
    pub fn peek_controls_enabled(&self, index: usize) -> [bool; PEEK_CONTROL_COUNT] {
        let content = self.preview.as_ref().map(|p| &p.content);
        let media = matches!(content, Some(PreviewContent::Media(_)));
        let image = matches!(content, Some(PreviewContent::Image { .. }));
        let ready = media && self.peek_media_status.ready && self.peek_media_status.error.is_none();
        let loading = self.peek_playback.is_some() && !ready && self.peek_media_status.error.is_none();
        [self.peek_neighbor(index, false).is_some(), self.peek_neighbor(index, true).is_some(), true, true, image, true, true, true, true,
            media && !loading, ready, ready, ready]
    }

    /// Reconciles the overlay and loads one shared preview for the current selection.
    pub fn sync_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let retargeted = self.peek.is_some() && self.peek_index().is_none() && self.retarget_peek();
        if retargeted {
            self.watch_peek_media(cx);
        }
        if self.peek.is_some() && self.peek_index().is_none() && !retargeted {
            peek_debug(|| format!("sync_preview: can't retarget (selected {}, modal {}, menu {})",
                self.tab().selected.len(), self.modal.is_some(), self.menu.is_some()));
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
                self.reset_preview_view();
                let key = self.next_preview_key;
                self.next_preview_key += 1;
                let cancel = Arc::new(AtomicBool::new(false));
                let trace = preview::Trace::new(&entry.name);
                let content = match preview_kind(&entry) {
                    PreviewKind::Read(read) => {
                        self.queue_preview_job(key, entry.clone(), read, false, cancel.clone(), trace.clone());
                        match read {
                            PreviewRead::Folder => PreviewContent::Folder { stats: None, measuring: true },
                            // The shell thumbnail shows while the image decodes.
                            PreviewRead::Image => PreviewContent::ImagePending { dimensions: None },
                            _ => PreviewContent::Loading,
                        }
                    }
                    PreviewKind::Pdf => {
                        self.discard_pending_preview();
                        self.open_pdf(key, entry.path.clone(), cancel.clone());
                        PreviewContent::Loading
                    }
                    PreviewKind::Ready(content) => {
                        self.discard_pending_preview();
                        if matches!(content, PreviewContent::Media(media::Kind::Video)) {
                            self.probe_video_size(key, entry.path.clone(), cx);
                        }
                        content
                    }
                };
                self.preview_trace = Some(trace);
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

        // PDF page textures: released with the PDF, and far pages evicted as it scrolls.
        let key = self.preview.as_ref().map(|p| p.key);
        let pages = match self.preview.as_ref().map(|p| &p.content) {
            Some(PreviewContent::Pdf(info)) => Some(info.pages.len()),
            _ => None,
        };
        for mut old in self.pdf_retired.drain(..) {
            old.release(window, cx);
        }
        if let Some(view) = &mut self.pdf_view {
            if Some(view.key) != key {
                view.release(window, cx);
                self.pdf_view = None;
            } else if let Some(count) = pages {
                view.evict(count, window, cx);
            }
        }
    }

    fn reset_preview_view(&mut self) {
        self.pane_list_scroll = UniformListScrollHandle::new();
        self.peek_list_scroll = UniformListScrollHandle::new();
        self.pane_pdf_scroll = ScrollHandle::new();
        self.peek_scroll = ScrollHandle::new();
        self.peek_zoom = None;
        self.peek_pan = None;
        self.full_image_requested = None;
    }

    fn queue_preview_job(&mut self, key: u64, entry: Arc<Entry>, read: PreviewRead, full: bool, cancel: Arc<AtomicBool>, trace: preview::Trace) {
        // The preview pane and Peek share the texture across monitors.
        let image_bounds = matches!(read, PreviewRead::Image | PreviewRead::Sniff).then(win::preview_image_pixel_bounds).flatten();
        let tx = self.tx.clone();
        let jobs = self.preview_jobs.get_or_insert_with(|| start_preview_worker(tx));
        let _ = jobs.force_send(Some(PreviewJob { key, entry, read, image_bounds, full, cancel, trace }));
    }

    fn open_pdf(&mut self, key: u64, path: PathBuf, cancel: Arc<AtomicBool>) {
        // The previous viewer's textures are released by `sync_preview` (it has the window);
        // its worker stops with its preview's cancel flag.
        if self.pdf_view.as_ref().is_some_and(|v| v.key == key) {
            return;
        }
        let tx = self.tx.clone();
        let view = pdf::PdfView::open(key, path, cancel, move |reply| {
            let _ = tx.send(Msg::Pdf { key, reply });
        });
        if let Some(old) = self.pdf_view.replace(view) {
            // Released (with the window) on the next `sync_preview`.
            self.pdf_retired.push(old);
        }
    }

    /// Zoomed past the display-sized texture: decode every source pixel (once per preview).
    pub fn request_full_image(&mut self) {
        let Some(p) = &self.preview else { return };
        if !matches!(p.content, PreviewContent::Image { full: false, .. }) || self.full_image_requested == Some(p.key) {
            return;
        }
        let (key, entry, cancel) = (p.key, p.entry.clone(), p.cancel.clone());
        self.full_image_requested = Some(key);
        let trace = self.preview_trace.clone().unwrap_or_else(|| preview::Trace::new(&entry.name));
        trace.mark("full decode requested");
        self.queue_preview_job(key, entry, PreviewRead::Image, true, cancel, trace);
    }

    /// Zooms Peek's image: wheel steps around `cursor`, or fit / 100%. Zooming past the
    /// display-sized texture starts a full-resolution decode.
    pub fn zoom_peek_image(&mut self, target: ZoomTarget, cursor: Option<(f32, f32)>, scale: f32, cx: &mut Context<Self>) {
        let Some(PreviewContent::Image { image, dimensions, full, .. }) = self.preview.as_ref().map(|p| &p.content) else { return };
        let Some(area) = self.peek_image_area.get() else { return };
        let area = (f32::from(area.size.width), f32::from(area.size.height));
        let natural = (dimensions.0 as f32 / scale, dimensions.1 as f32 / scale);
        let fit = preview::zoom::fit(natural, area);
        let shown = |zoom: f32| (natural.0 * zoom, natural.1 * zoom);
        let current = self.peek_zoom.unwrap_or(ImageZoom { zoom: fit, offset: (0., 0.) });
        let offset = preview::zoom::clamp(current.offset, shown(current.zoom), area);
        let new = match target {
            ZoomTarget::Step(notches) => preview::zoom::step(current.zoom, fit, notches),
            ZoomTarget::Fit => fit,
            ZoomTarget::Actual => 1.,
        };
        let texture_width = image.size(0).width.0 as f32;
        let needs_detail = !full && natural.0 * new * scale > texture_width * 1.05;
        if (new - fit).abs() < 1e-4 {
            self.peek_zoom = None;
        } else {
            let cursor = cursor.unwrap_or((area.0 / 2., area.1 / 2.));
            let offset = preview::zoom::anchor(offset, cursor, current.zoom, new);
            self.peek_zoom = Some(ImageZoom { zoom: new, offset: preview::zoom::clamp(offset, shown(new), area) });
        }
        if needs_detail {
            self.request_full_image();
        }
        self.announce(format!("{}%", (new * 100.).round()));
        cx.notify();
    }

    /// Reloads the current preview from disk (Peek's Reload).
    pub fn reload_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            self.stop_peek_playback();
            self.discard_pending_preview();
        }
        cx.notify();
    }

    fn dismiss_peek_window(&mut self, cx: &mut Context<Self>) {
        if let Some(peek) = self.peek.take() {
            peek_debug(|| format!("dismiss (window {})", peek.window.is_some()));
            self.stop_peek_playback();
            let owner = peek.owner;
            if peek.window.is_some() {
                // Can run mid-render of Peek, so hide outside the current update.
                if let Some((_, hwnd)) = self.peek_window {
                    cx.spawn(async move |this, cx| {
                        // The shared HWND may already belong to a newer opening.
                        if this.read_with(cx, |this, _| !this.peek_is_shown()).unwrap_or(false) {
                            peek_debug(|| "dismiss: hide hwnd".into());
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

    pub fn start_peek_media(&mut self, window: &Window, cx: &App) {
        if self.peek_playback.is_none() && self.peek_media_status.error.is_none() {
            if let Some(Preview { entry, content: PreviewContent::Media(kind), .. }) = &self.preview {
                let (path, kind) = (entry.path.clone(), *kind);
                self.start_peek_playback(path, kind, window, cx);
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
        self.search_open = false;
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
                        format!("Folio can't find \"{}\". Check the spelling and try again.", path.display())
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
                self.announce(msg);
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
        self.search_open = true;
        self.editing_path = false;
        self.completions.clear();
        self.filter_input.update(cx, |s, cx| {
            s.select_all(window, cx);
            s.focus(window, cx);
        });
        cx.notify();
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
        self.search_open = false;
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
                    None => self.announce("Open a folder first to search inside it."),
                    _ => {}
                }
            }
            // Leaving an empty search field puts the path back.
            InputEvent::Blur if state.read(cx).value().is_empty() => {
                self.search_open = false;
                cx.notify();
            }
            _ => {}
        }
    }

    // ---- rename & new folder ------------------------------------------------------------------

    pub fn start_rename(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.tab().entries.iter().find(|e| e.path == path).cloned() else { return };
        if !entry.is_real() || path.parent().is_none() {
            self.announce("This item can't be renamed here.");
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
                self.follow_moves(&[(r.path.clone(), new_path.clone())], cx);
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
                    self.announce(format!("Rename cancelled: {err}"));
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
            self.announce("New folders can only be created inside a folder.");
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
            Err(e) => self.announce(format!("Couldn't create a folder: {e}")),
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
            Err(e) => self.announce(e),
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
            None => self.announce("Open a folder to paste into."),
        }
    }

    pub fn paste_into(&mut self, dest: PathBuf, cx: &mut Context<Self>) {
        let Some((paths, cut)) = win::clipboard_files() else {
            self.announce("There are no files on the clipboard.");
            cx.notify();
            return;
        };
        let seq = cut.then(win::clipboard_sequence);
        let receiver = self.tab().id;
        self.start_op_ex(if cut { Kind::Move } else { Kind::Copy }, paths, Some(dest), seq, true, Some(receiver), cx);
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
            let detail = not.first().and_then(|p| p.parent()).map(|p| p.display().to_string());
            let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
                if !recyclable.is_empty() {
                    this.start_op(Kind::Recycle, recyclable.clone(), None, cx);
                }
                this.start_op(Kind::DeletePermanently, not.clone(), None, cx);
            });
            self.open_modal(
                Modal::Confirm {
                    title: "No Recycle Bin here".into(),
                    cancel: "Cancel".into(),
                    detail,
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
            Modal::Confirm { title: "Delete permanently?".into(), message, confirm: "Delete permanently".into(), cancel: "Cancel".into(), detail: None, danger: true, on_confirm },
            window,
            cx,
        );
    }

    // ---- operations ---------------------------------------------------------------------------

    /// Starts an operation from the focused tab (it's the one that shows what arrived).
    pub fn start_op(&mut self, kind: Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, cx: &mut Context<Self>) {
        let receiver = self.tab().id;
        self.start_op_ex(kind, sources, dest, None, true, Some(receiver), cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn start_op_ex(
        &mut self,
        kind: Kind,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
        clip_seq: Option<u32>,
        record_undo: bool,
        receiver: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        let op = ops::start(kind, sources, dest);
        self.announce(format!("{}…", op.label()));
        self.ops.push(OpEntry::new(op, clip_seq, record_undo, receiver));
        self.ops_minimized = false;
        cx.notify();
    }

    pub fn cancel_op(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.ops.iter().find(|e| e.op.id == id) {
            e.op.cancel();
        }
        self.announce("Cancelling…");
        cx.notify();
    }

    /// Answers the conflict shown on operation `op_id`'s card.
    pub fn answer_conflict(&mut self, op_id: u64, resolution: Resolution, cx: &mut Context<Self>) {
        if let Some(e) = self.ops.iter_mut().find(|e| e.op.id == op_id) {
            if let Some(c) = e.status.conflict.take() {
                e.op.answer(resolution, e.apply_all);
                // Don't show the conflict we just answered again.
                e.answered = Some((c.source, c.target, Instant::now()));
            }
        }
        cx.notify();
    }

    pub fn toggle_conflict_apply_all(&mut self, op_id: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.ops.iter_mut().find(|e| e.op.id == op_id) {
            e.apply_all = !e.apply_all;
        }
        cx.notify();
    }

    pub fn dismiss_card(&mut self, id: u64, cx: &mut Context<Self>) {
        self.op_cards.retain(|c| c.id != id);
        cx.notify();
    }

    pub fn hover_card(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) {
        if let Some(c) = self.op_cards.iter_mut().find(|c| c.id == id) {
            c.hovered = hovered;
        }
        cx.notify();
    }

    pub fn toggle_card_details(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(CardState::Problem { expanded }) = self.op_cards.iter_mut().find(|c| c.id == id).map(|c| &mut c.state) {
            *expanded = !*expanded;
        }
        cx.notify();
    }

    /// Whether the card's Undo still undoes its operation (its step is the top one).
    pub fn card_can_undo(&self, card: &OpCard) -> bool {
        card.state == CardState::Done && card.undo_depth.is_some_and(|d| d == self.undo_stack.len())
    }

    pub fn undo_card(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = self.op_cards.iter().find(|c| c.id == id) else { return };
        if !self.card_can_undo(card) {
            return;
        }
        let recycled = card.kind == Kind::Recycle;
        let before = self.undo_stack.len();
        self.undo(&Undo, window, cx);
        if self.undo_stack.len() == before {
            // Blocked (e.g. a rename box is open): nothing was undone.
            return;
        }
        if recycled {
            if let Some(c) = self.op_cards.iter_mut().find(|c| c.id == id) {
                c.state = CardState::Undone;
                c.title = "Undone".into();
                c.note = format!("Restoring {} from the Recycle Bin", items_text(c.done));
                c.ttl = CARD_BRIEF_TTL;
                c.left = Some(CARD_BRIEF_TTL);
            }
        } else {
            // Undoing a copy / move runs as an operation with its own card.
            self.op_cards.retain(|c| c.id != id);
        }
        cx.notify();
    }

    pub fn retry_card(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.op_cards.iter().find(|c| c.id == id).map(|c| c.record.clone()) else { return };
        self.op_cards.retain(|c| c.id != id);
        self.retry_record(&record, window, cx);
    }

    pub fn card_details(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.op_cards.iter().find(|c| c.id == id).map(|c| c.record.clone()) else { return };
        if let Some(i) = self.history.iter().position(|r| r.title == record.0 && r.when == record.1) {
            self.show_history_details(i, window, cx);
        }
    }

    pub fn set_ops_minimized(&mut self, minimized: bool, cx: &mut Context<Self>) {
        self.ops_minimized = minimized;
        cx.notify();
    }

    pub fn set_ops_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        self.ops_expanded = expanded;
        cx.notify();
    }

    fn on_op_finished(&mut self, i: usize, cx: &mut Context<Self>) {
        let (kind, dest, sources, status, clip_seq, record_undo, started, receiver) = {
            let e = &self.ops[i];
            (e.op.kind, e.op.dest.clone(), e.op.sources.clone(), e.status.clone(), e.clip_seq, e.record_undo, e.started, e.receiver)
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
        let when = chrono::Local::now().format("%m/%d/%Y %I:%M:%S %p").to_string();
        let undo_before = self.undo_stack.len();
        self.history.insert(
            0,
            HistoryRecord {
                title: text.clone(),
                when: when.clone(),
                kind,
                dest: dest.clone(),
                results: status.results.clone(),
                details: status.details.clone(),
            },
        );
        self.history.truncate(HISTORY_LIMIT);
        // Merge with what other windows saved and persist, on the History worker; the
        // merged list comes back as `Msg::HistorySaved`.
        persist_history(self.history.clone(), self.tx.clone());
        // Collections follow what was moved (undo reports current → original location).
        if matches!(kind, Kind::Move | Kind::Undo) {
            let moves: Vec<(PathBuf, PathBuf)> = status
                .results
                .iter()
                .filter(|r| r.outcome == Outcome::Done)
                .filter_map(|r| Some((r.source.clone(), r.target.clone()?)))
                .collect();
            self.follow_moves(&moves, cx);
        }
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
        let pushed = record_undo && matches!(kind, Kind::Recycle | Kind::Copy | Kind::Move) && self.undo_stack.len() != undo_before
            || (self.undo_stack.len() == 50 && undo_before == 50 && record_undo && matches!(kind, Kind::Copy | Kind::Move) && !status.effects.is_empty());
        let undo_depth = pushed.then_some(self.undo_stack.len());
        let id = self.ops[i].op.id;
        let card = finished_card(id, kind, &sources, dest.as_deref(), home_dir().as_deref(), &status, (text.clone(), when), undo_depth, receiver);
        self.op_cards.retain(|c| c.id != id);
        self.op_cards.push(card);
        // Keep the stack short: drop the oldest card, preferring ones that fade anyway.
        while self.op_cards.len() > MAX_CARDS {
            let i = self.op_cards.iter().position(|c| !matches!(c.state, CardState::Problem { .. })).unwrap_or(0);
            self.op_cards.remove(i);
        }

        // Select what landed in the destination, like Explorer: in the tab it was pasted or
        // dropped into (if it still shows the destination), never in other tabs on that folder.
        let targets: Vec<PathBuf> =
            status.results.iter().filter(|r| r.outcome == Outcome::Done).filter_map(|r| r.target.clone()).collect();
        // Folders whose listing changed, as lexical keys: each computed once, and comparing
        // them never touches the disk (live tabs also reload from the folder watcher).
        let affected: HashSet<String> = sources
            .iter()
            .filter_map(|s| s.parent())
            // Undo moves items to their original folders.
            .chain(status.results.iter().filter_map(|r| r.target.as_ref()?.parent()))
            .chain(dest.as_deref())
            .map(lexical_key)
            .collect();
        let dest_key = dest.as_deref().map(lexical_key);
        let arrivals = dest_key.as_deref().filter(|_| !targets.is_empty()).and_then(|k| arrival_tab(&self.tabs, receiver, k));
        // Only what the operation touched can have vanished from search results.
        let scope: Vec<String> = {
            let keys: HashSet<String> = sources.iter().chain(status.results.iter().map(|r| &r.source)).map(|p| lexical_key(p)).collect();
            keys.into_iter().collect()
        };
        for ix in 0..self.tabs.len() {
            let Some(dir) = self.tabs[ix].location.dir().map(Path::to_path_buf) else {
                if matches!(self.tabs[ix].location, Location::Search { .. }) && kind != Kind::Copy && !scope.is_empty() {
                    // Drop vanished search results without re-running the search: checked
                    // on a worker thread, applied by `Msg::SearchPruned` if still current.
                    let t = &self.tabs[ix];
                    let (tab, generation, entries, scope, tx) = (t.id, t.generation, t.all.clone(), scope.clone(), self.tx.clone());
                    std::thread::spawn(move || {
                        let gone = vanished_results(&entries, &scope);
                        if !gone.is_empty() {
                            let _ = tx.send(Msg::SearchPruned { tab, generation, gone });
                        }
                    });
                }
                continue;
            };
            let key = lexical_key(&dir);
            if affected.contains(&key) {
                if arrivals == Some(ix) {
                    self.tabs[ix].pending_view =
                        Some(ViewState { selected: targets.clone(), cursor: targets.first().cloned(), scroll: None });
                }
                self.reload_tab(ix, true, cx);
            }
        }
        cx.notify();
    }

    // ---- undo, retry, history ------------------------------------------------------------------

    pub fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.list_keys_blocked() {
            return;
        }
        let Some(step) = self.undo_stack.pop() else {
            self.announce("Nothing to undo.");
            cx.notify();
            return;
        };
        let what = step.describe();
        match step {
            UndoStep::Rename { from, to } => {
                let name = from.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                match ops::rename(&to, &name) {
                    Ok(p) => {
                        self.follow_moves(&[(to.clone(), p.clone())], cx);
                        // Every tab on the folder refreshes; only the focused one (where Undo
                        // was pressed) selects the item, the others keep their selection.
                        let parent = p.parent().map(lexical_key);
                        let receiver = Some(self.tab().id);
                        let selects = parent.as_deref().and_then(|k| arrival_tab(&self.tabs, receiver, k));
                        for ix in 0..self.tabs.len() {
                            if self.tabs[ix].location.dir().map(lexical_key) != parent {
                                continue;
                            }
                            if selects == Some(ix) {
                                self.tabs[ix].pending_view = Some(ViewState { selected: vec![p.clone()], cursor: Some(p.clone()), scroll: None });
                            }
                            self.reload_tab(ix, true, cx);
                        }
                        self.announce(format!("Undid {what}"));
                    }
                    Err(e) => self.announce(format!("Couldn't undo the {what}: {e}")),
                }
            }
            UndoStep::NewFolder { path } => match std::fs::remove_dir(&path) {
                Ok(()) => self.announce(format!("Undid {what}")),
                Err(_) => self.announce(format!("Couldn't undo the {what}: it isn't empty or no longer exists.")),
            },
            UndoStep::NewFile { path, stamp } => {
                let unchanged = path.symlink_metadata().map(|m| m.len() == 0).unwrap_or(false) && ops::stamp(&path, true) == stamp;
                if !unchanged {
                    self.announce(format!("Couldn't undo the {what}: the file was changed or is gone, so it was left alone."));
                } else {
                    match std::fs::remove_file(&path) {
                        Ok(()) => self.announce(format!("Undid {what}")),
                        Err(e) => self.announce(format!("Couldn't undo the {what}: {e}")),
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
                    self.announce(format!("The {what} can't be undone automatically — see Details for why."));
                } else {
                    self.announce(format!("Undoing the {what}"));
                }
                let op = ops::start_undo(effects);
                let receiver = Some(self.tab().id);
                self.ops.push(OpEntry::new(op, None, false, receiver));
                self.ops_minimized = false;
            }
        }
        cx.notify();
    }

    pub fn retry(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rec) = self.history.get(index) else { return };
        let mut items: Vec<_> = rec.retryable().cloned().collect();
        let (kind, dest) = (rec.kind, rec.dest.clone());
        if items.is_empty() {
            self.announce("Nothing left to retry.");
            return;
        }
        self.close_modal(window, cx);
        let tx = self.tx.clone();
        let receiver = self.tab().id;
        std::thread::spawn(move || {
            items.retain(|p| p.symlink_metadata().is_ok());
            let _ = tx.send(Msg::RetryReady { kind, dest, items, receiver });
        });
    }

    pub fn show_history(&mut self, _: &ShowHistory, window: &mut Window, cx: &mut Context<Self>) {
        self.open_modal(Modal::History, window, cx);
    }

    pub fn show_history_details(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rec) = self.history.get(index) {
            let mut results = rec.results.clone();
            results.extend(rec.details.iter().cloned());
            let title = rec.title.clone();
            let record = Some((rec.title.clone(), rec.when.clone()));
            self.modal = None;
            self.open_modal(Modal::results(title, results, record), window, cx);
        }
    }

    /// Retries the History record shown in a Results dialog.
    pub fn retry_record(&mut self, record: &(String, String), window: &mut Window, cx: &mut Context<Self>) {
        match self.history.iter().position(|r| r.title == record.0 && r.when == record.1) {
            Some(i) => self.retry(i, window, cx),
            None => self.announce("That operation is no longer in History."),
        }
        cx.notify();
    }

    /// Asks an app that had a failed item open to close, on a worker thread (it may take a
    /// few seconds, or the app may ask to save first). Never forces it.
    pub fn close_lock_holder(&mut self, holder: win::LockHolder, cx: &mut Context<Self>) {
        self.announce(format!("Asking {} to close…", holder.name));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let text = match win::close_app(&holder) {
                Ok(true) => format!("{} closed. Choose Retry to try again.", holder.name),
                Ok(false) => format!("{} is still open; it may be asking you to save your work.", holder.name),
                Err(e) => e,
            };
            let _ = tx.send(Msg::Announce(text));
        });
        cx.notify();
    }

    // ---- drag & drop --------------------------------------------------------------------------

    /// Decides copy vs move for a drop like Explorer: Ctrl copies, Shift moves, otherwise
    /// same drive moves and different drives copy.
    pub fn drop_kind(sources: &[PathBuf], dest: &Path, external: bool) -> Result<Kind, String> {
        let (ctrl, shift) = win::modifier_keys();
        Self::drop_kind_for(&DragSources::new(sources, |p| p.is_dir()), dest, external, ctrl, shift)
    }

    /// `drop_kind` for sources described once per drag. Paths are compared lexically (the
    /// operation itself still refuses a folder inside itself after resolving links).
    fn drop_kind_for(sources: &DragSources, dest: &Path, external: bool, ctrl: bool, shift: bool) -> Result<Kind, String> {
        if sources.items.is_empty() {
            return Err("Nothing to drop".into());
        }
        let dest_key = lexical_key(dest);
        if sources.items.iter().any(|s| s.key == dest_key || (s.is_dir && key_within(&dest_key, &s.key))) {
            return Err("Can't put a folder inside itself".into());
        }
        let dest_volume = fs::volume_root(dest);
        let same_volume = sources.items.iter().all(|s| s.volume == dest_volume);
        // Drops from other apps always copy: GPUI reports "Copy" to the source's drag
        // cursor, so the shell badge, Folio's hint and the result always agree.
        let kind = if ctrl || external {
            Kind::Copy
        } else if shift || same_volume {
            Kind::Move
        } else {
            Kind::Copy
        };
        if kind == Kind::Move && sources.items.iter().all(|s| s.parent.as_deref() == Some(dest_key.as_str())) {
            return Err("Already in this folder".into());
        }
        Ok(kind)
    }

    /// What's known about `sources`, worked out once per drag (not on every hover).
    fn drag_sources(&mut self, sources: &[PathBuf]) -> Rc<DragSources> {
        if let Some(known) = self.drag_sources.as_ref().filter(|d| d.paths.as_slice() == sources) {
            return known.clone();
        }
        // Folder-ness from the listing when the items are in it (no disk access).
        let listed: HashMap<&Path, bool> = self.tab().all.iter().map(|e| (e.path.as_path(), e.is_dir)).collect();
        let made = Rc::new(DragSources::new(sources, |p| listed.get(p).copied().unwrap_or_else(|| p.is_dir())));
        self.drag_sources = Some(made.clone());
        made
    }

    /// Called by drop targets while dragging over them, to preview what a drop would do.
    pub fn hover_drop(&mut self, sources: &[PathBuf], dest: &Path, position: Point<Pixels>, external: bool) {
        let external = external && !self.is_own_drag_out(sources);
        let (ctrl, shift) = win::modifier_keys();
        let hover = HoverDrop { sources: self.drag_sources(sources), dest: dest.to_path_buf(), position, external };
        self.hint_next = Some(drop_hint_for(&hover, ctrl, shift, &mut self.hint_cache));
        self.hover_next = Some(hover);
    }

    /// Ctrl or Shift pressed or released: refreshes a tab drag's or file drag's preview.
    pub fn modifiers_changed(&mut self, ctrl: bool, cx: &mut Context<Self>) {
        self.dock_modifiers_changed(ctrl, cx);
        self.drop_modifiers_changed(cx);
    }

    /// Ctrl or Shift pressed or released during a file drag: redoes the shown folder hint at
    /// once (the pointer may not move again before the drop), so the hint, the cached result
    /// and what the drop does stay in step.
    pub fn drop_modifiers_changed(&mut self, cx: &mut Context<Self>) {
        if !cx.has_active_drag() {
            return;
        }
        let Some(hover) = self.hover_shown.clone() else { return };
        if self.drop_hint.as_ref().is_none_or(|h| h.target != hover.dest) {
            return;
        }
        let (ctrl, shift) = win::modifier_keys();
        let hint = drop_hint_for(&hover, ctrl, shift, &mut self.hint_cache);
        if self.drop_hint.as_ref() != Some(&hint) {
            self.announcement = hint.text.clone();
            self.drop_hint = Some(hint);
            cx.notify();
        }
    }

    /// A drop hint with fixed text (targets that aren't folders, like the collection header).
    pub fn show_drop_hint(&mut self, target: PathBuf, text: String, ok: bool, position: Point<Pixels>) {
        self.hint_next = Some(DropHint { target, text, ok, position });
        self.hover_next = None;
    }

    pub fn clear_drop_hint(&mut self) {
        self.hint_next = None;
        self.drop_hint = None;
        self.hint_cache = None;
        self.hover_next = None;
        self.hover_shown = None;
    }

    /// Root-level drag-move handler: commits the hint chosen by targets this frame.
    pub fn commit_drop_hint(&mut self, cx: &mut Context<Self>) {
        let next = self.hint_next.take();
        // The folder behind the hint shown (none for fixed hints and outside any target).
        self.hover_shown = self.hover_next.take().filter(|h| next.as_ref().is_some_and(|n| n.target == h.dest));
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

    /// Items dropped on folder `dest` of tab `receiver` (the tab drawn with that target: its
    /// list, a row in it, its tab in a strip; the sidebar passes the focused tab).
    pub fn drop_on(&mut self, sources: Vec<PathBuf>, dest: PathBuf, external: bool, receiver: u64, cx: &mut Context<Self>) {
        if std::env::var_os("FOLIO_DEBUG").is_some() {
            eprintln!("drop {sources:?} -> {dest:?} external={external} tab={receiver}");
        }
        self.drop_hint = None;
        self.hover_next = None;
        self.hover_shown = None;
        let external = external && !self.is_own_drag_out(&sources);
        // Do exactly what the hint showed for this target, even if a modifier key was
        // released at the same instant as the mouse button.
        let info = self.drag_sources(&sources);
        let shown = shown_drop(self.hint_cache.take(), &dest, info.id);
        // The drag is over: the next one describes its own sources.
        self.drag_sources = None;
        let (ctrl, shift) = win::modifier_keys();
        match shown.unwrap_or_else(|| Self::drop_kind_for(&info, &dest, external, ctrl, shift)) {
            Ok(kind) => self.start_op_ex(kind, sources, Some(dest), None, true, Some(receiver), cx),
            Err(e) => {
                self.announce(e);
                cx.notify();
            }
        }
    }

    /// Whether a shell drop carries exactly the items this window dragged out, i.e. the user
    /// dragged out of the window and back in. Such drops behave like internal drags (move
    /// within the volume; nothing happens over the items' own folder) instead of copying.
    fn is_own_drag_out(&self, sources: &[PathBuf]) -> bool {
        // Both lists come from the same drag, so comparing lexical keys is enough.
        self.dragging_out.as_ref().is_some_and(|out| out.len == sources.len() && sources.iter().all(|s| out.keys.contains(&lexical_key(s))))
    }

    pub fn drag_out(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_active_drag(window);
        // Several drag-move events can arrive before the internal drag stops. Start only one
        // shell drag: a second one fails at once and its "done" message would clear
        // `dragging_out` while the real drag is still running, so dropping back in would copy.
        if self.dragging_out.is_some() {
            return;
        }
        self.drop_hint = None;
        self.drag_out_gen += 1;
        let generation = self.drag_out_gen;
        self.dragging_out = Some(DragOut { generation, len: paths.len(), keys: paths.iter().map(|p| lexical_key(p)).collect() });
        let (tx, tx2) = (self.tx.clone(), self.tx.clone());
        win::start_drag_out(
            paths,
            move || {
                let _ = tx.send(Msg::DragOutEnded(generation));
            },
            move || {
                let _ = tx2.send(Msg::DragOutDone);
            },
        );
        cx.notify();
    }

    // ---- menus ----------------------------------------------------------------------------------

    pub fn open_menu(&mut self, label: &str, position: Point<Pixels>, items: Vec<MenuItem>, window: &mut Window, cx: &mut Context<Self>) {
        let highlighted = items.iter().position(MenuItem::is_enabled);
        self.menu_anchor = position;
        self.submenu_rows.borrow_mut().clear();
        self.menu = Some(Menu { label: label.into(), position, items, highlighted, max_height: None, sub: None });
        self.menu_scroll.set_offset(point(px(0.), px(0.)));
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
        // Escape leaves a submenu first, like Windows.
        if self.menu.as_mut().and_then(|m| m.sub.take()).is_some() {
            cx.notify();
            return;
        }
        self.close_menu(window, cx);
    }

    fn menu_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else { return };
        if let Some(sub) = menu.sub.as_mut().filter(|s| s.keyboard) {
            let n = sub.items.len();
            let mut i = sub.highlighted.unwrap_or(if forward { n.saturating_sub(1) } else { 0 });
            for _ in 0..n {
                i = if forward { (i + 1) % n } else { (i + n - 1) % n };
                if sub.items[i].is_enabled() {
                    sub.highlighted = Some(i);
                    if let Some(label) = sub.items[i].label() {
                        self.announcement = label.to_string();
                    }
                    break;
                }
            }
            cx.notify();
            return;
        }
        menu.sub = None;
        let n = menu.items.len();
        if n == 0 {
            return;
        }
        let mut i = menu.highlighted.unwrap_or(if forward { n - 1 } else { 0 });
        for _ in 0..n {
            i = if forward { (i + 1) % n } else { (i + n - 1) % n };
            if menu.items[i].is_enabled() {
                menu.highlighted = Some(i);
                self.menu_scroll.scroll_to_item(i);
                if let Some(label) = menu.items[i].label() {
                    self.announcement = label.to_string();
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
            Some(MenuItem::Action { enabled: true, handler, .. } | MenuItem::Cell { handler, .. }) => handler.clone(),
            Some(MenuItem::Submenu { .. }) => {
                self.open_submenu(ix, true, cx);
                return;
            }
            _ => return,
        };
        self.close_menu(window, cx);
        handler(self, window, cx);
        cx.notify();
    }

    /// Runs an item of the open submenu.
    pub fn submenu_activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let handler = match self.menu.as_ref().and_then(|m| m.sub.as_ref()).and_then(|s| s.items.get(ix)) {
            Some(MenuItem::Action { enabled: true, handler, .. } | MenuItem::Cell { handler, .. }) => handler.clone(),
            _ => return,
        };
        self.close_menu(window, cx);
        handler(self, window, cx);
        cx.notify();
    }

    /// Opens the submenu of item `parent` (`keyboard`: and moves the keyboard into it).
    pub fn open_submenu(&mut self, parent: usize, keyboard: bool, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else { return };
        let Some(MenuItem::Submenu { items, label, .. }) = menu.items.get(parent) else { return };
        if menu.sub.as_ref().is_some_and(|s| s.parent == parent) {
            if let Some(sub) = &mut menu.sub {
                if keyboard && !sub.keyboard {
                    sub.keyboard = true;
                    sub.highlighted = sub.items.iter().position(MenuItem::is_enabled);
                }
            }
        } else {
            let items = items.iter().map(MenuItem::clone).collect::<Vec<_>>();
            let highlighted = if keyboard { items.iter().position(MenuItem::is_enabled) } else { None };
            self.announcement = format!("{label} submenu");
            menu.sub = Some(SubMenu { parent, items, highlighted, keyboard });
        }
        menu.highlighted = Some(parent);
        cx.notify();
    }

    pub fn menu_open_sub(&mut self, _: &MenuOpenSub, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.menu.as_ref().and_then(|m| m.highlighted) {
            self.open_submenu(ix, true, cx);
        }
    }

    pub fn menu_close_sub(&mut self, _: &MenuCloseSub, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            if menu.sub.take().is_some() {
                cx.notify();
            }
        }
    }

    pub fn menu_confirm(&mut self, _: &MenuConfirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_ref() else { return };
        if let Some(ix) = menu.sub.as_ref().filter(|s| s.keyboard).and_then(|s| s.highlighted) {
            self.submenu_activate(ix, window, cx);
        } else if let Some(ix) = menu.highlighted {
            self.menu_activate(ix, window, cx);
        }
    }

    pub fn item_menu(&self, _cx: &App) -> Vec<MenuItem> {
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
        // Grouped like Windows' own menu: open · path and pin · clipboard · manage · Windows · properties.
        let mut items = vec![item("Open", |this: &mut Explorer, w, cx| this.open_selected(&OpenSelected, w, cx)).key("Enter").bold()];
        if let Some(d) = single_dir.clone() {
            let p = d.path.clone();
            items.push(item("Open in new tab", move |this: &mut Explorer, w, cx| this.open_tab_at(Location::Dir(p.clone()), w, cx)).icon("icons/panel-top.svg"));
            let p = d.path.clone();
            items.push(
                item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(p.clone()), None, cx)).icon("icons/app-window.svg"),
            );
        }
        if let Some(f) = single_file {
            let p = f.path.clone();
            items.push(item("Open with…", move |this: &mut Explorer, _, _| this.open_with(p.clone())).icon("icons/external-link.svg"));
        }
        if let Some(d) = single.clone().filter(|e| e.is_dir && e.is_real()) {
            let p = d.path.clone();
            items.push(item("Open in Terminal", move |this: &mut Explorer, _, _| this.open_terminal(p.clone())).icon("icons/square-terminal.svg"));
        }
        if let Some(e) = single.clone().filter(|_| in_search) {
            let p = e.path.clone();
            items.push(item("Open file location", move |this: &mut Explorer, w, cx| this.open_containing_folder(p.clone(), w, cx)).icon("icons/folder-open.svg"));
        }
        items.push(MenuItem::Separator);
        items.push(item("Copy as path", |this: &mut Explorer, w, cx| this.copy_path(&CopyPath, w, cx)).key("Ctrl+Shift+C").icon("icons/link.svg"));
        // Only when every selected item is a real file or folder (never silently add part of a selection).
        if !entries.is_empty() && entries.iter().all(|e| e.is_real()) {
            let paths: AddItems = entries.iter().map(|e| (e.path.clone(), !e.is_dir)).collect();
            items.push(item("Add to collection…", move |this: &mut Explorer, w, cx| this.open_add_picker(paths.clone(), w, cx)).icon("icons/layers.svg"));
        }
        items.push(MenuItem::Separator);
        items.push(item("Cut", |this: &mut Explorer, w, cx| this.cut(&Cut, w, cx)).key("Ctrl+X").enabled(any_real).icon("icons/scissors.svg"));
        items.push(item("Copy", |this: &mut Explorer, w, cx| this.copy(&Copy, w, cx)).key("Ctrl+C").enabled(any_real).icon("icons/copy.svg"));
        if let Some(d) = single_dir {
            let p = d.path.clone();
            items.push(item("Paste into folder", move |this: &mut Explorer, _, cx| this.paste_into(p.clone(), cx)).enabled(clip).icon("icons/clipboard-paste.svg"));
        }
        items.push(MenuItem::Separator);
        items.push(
            item("Rename", |this: &mut Explorer, w, cx| this.rename_selected(&Rename, w, cx))
                .key("F2")
                .enabled(single.is_some() && any_real)
                .icon("icons/pencil.svg"),
        );
        items.push(item("Delete", |this: &mut Explorer, w, cx| this.delete(&Delete, w, cx)).key("Del").enabled(any_real).icon("icons/trash.svg"));
        items.push(
            item("Delete permanently…", |this: &mut Explorer, w, cx| this.delete_permanently(&DeletePermanently, w, cx))
                .key("Shift+Del")
                .enabled(any_real)
                .icon("icons/trash-2.svg")
                .danger(),
        );
        items.push(MenuItem::Separator);
        if let Some(e) = single {
            let p = e.path.clone();
            items.push(item("Show in Windows Explorer", move |_: &mut Explorer, _, _| win::reveal_in_explorer(&p)).icon("icons/folder-search.svg"));
        }
        let pos = self.cursor_menu_position();
        items.push(
            item("Show more options", move |this: &mut Explorer, w, cx| this.shell_menu_at(pos, true, w, cx))
                .key("Shift+Right-click")
                .enabled(any_real)
                .icon("icons/ellipsis.svg"),
        );
        items.push(MenuItem::Separator);
        items.push(item("Properties", |this: &mut Explorer, w, cx| this.properties(&Properties, w, cx)).key("Alt+Enter").icon("icons/info.svg"));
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
        // Like Explorer's: View and Sort by open beside the menu instead of listing every choice.
        let mut items = vec![
            submenu("View", "icons/layout-grid.svg", self.view_modes_menu(cx)),
            submenu("Sort by", "icons/arrow-up-down.svg", self.sort_menu(cx)),
            item("Refresh", |this: &mut Explorer, w, cx| this.refresh(&Refresh, w, cx)).key("F5").icon("icons/refresh-cw.svg"),
            MenuItem::Separator,
        ];
        items.extend(self.new_menu());
        items.push(MenuItem::Separator);
        items.push(item("Paste", |this: &mut Explorer, w, cx| this.paste(&Paste, w, cx)).key("Ctrl+V").enabled(has_dir && clip).icon("icons/clipboard-paste.svg"));
        items.push(item("Paste shortcut", |this: &mut Explorer, _, cx| this.paste_shortcut(cx)).enabled(has_dir && clip));
        items.push(item("Select all", |this: &mut Explorer, w, cx| this.select_all(&SelectAll, w, cx)).key("Ctrl+A"));
        items.push(MenuItem::Separator);
        items.push(
            item("Copy folder path", |this: &mut Explorer, _, cx| {
                if let Some(d) = this.tab().location.dir() {
                    cx.write_to_clipboard(ClipboardItem::new_string(format!("\"{}\"", d.display())));
                    this.announce("Copied folder path");
                }
            })
            .enabled(has_dir)
            .icon("icons/link.svg"),
        );
        if let Some(d) = dir {
            let p = d.clone();
            items.push(item("Add this folder to collection…", move |this: &mut Explorer, w, cx| this.open_add_picker(vec![(p.clone(), false)], w, cx)).icon("icons/layers.svg"));
            let p = d.clone();
            let excluded = cx.global::<Prefs>().index_excludes.iter().any(|x| fs::same_path_lexical(x, &p));
            items.push(
                item(if excluded { "Include in Quickdraw again" } else { "Exclude from Quickdraw" }, move |this: &mut Explorer, _, cx| {
                    this.toggle_search_exclude(p.clone(), cx)
                })
                .icon(if excluded { "icons/search.svg" } else { "icons/search-x.svg" }),
            );
            let p = d.clone();
            items.push(item("Open in Terminal", move |this: &mut Explorer, _, _| this.open_terminal(p.clone())).icon("icons/square-terminal.svg"));
            let p = d.clone();
            items.push(item("Open in Windows Explorer", move |_: &mut Explorer, _, _| win::open_in_explorer(&p)).icon("icons/folder-search.svg"));
            let pos = self.cursor_menu_position();
            items.push(
                item("Show more options", move |this: &mut Explorer, w, cx| this.shell_menu_at(pos, false, w, cx)).key("Shift+Right-click").icon("icons/ellipsis.svg"),
            );
            items.push(MenuItem::Separator);
            let p = d.clone();
            items.push(item("Folder properties", move |this: &mut Explorer, w, cx| this.show_properties(vec![p.clone()], w, cx)).icon("icons/info.svg"));
        }
        items
    }

    pub fn sort_menu(&self, _cx: &App) -> Vec<MenuItem> {
        let p = self.tab();
        let mut items: Vec<MenuItem> = [
            ("Name", SortKey::Name),
            ("Date modified", SortKey::Modified),
            ("Type", SortKey::Kind),
            ("Size", SortKey::Size),
        ]
        .into_iter()
        .map(|(label, key)| item(label, move |this: &mut Explorer, _, cx| this.set_sort(key, cx)).checked(p.sort == key))
        .collect();
        if matches!(self.tab().location, Location::Search { .. } | Location::RecycleBin) {
            let label = if self.tab().location == Location::RecycleBin { "Original location" } else { "Folder" };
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
        items.push(MenuItem::Separator);
        items.push(item("Larger (Ctrl+wheel up)", |this: &mut Explorer, _, cx| this.view_step(true, cx)).key("Ctrl+="));
        items.push(item("Smaller (Ctrl+wheel down)", |this: &mut Explorer, _, cx| this.view_step(false, cx)).key("Ctrl+-"));
        items
    }

    pub fn new_menu(&self) -> Vec<MenuItem> {
        let has_dir = self.tab().location.dir().is_some();
        vec![
            item("New folder", |this: &mut Explorer, w, cx| this.new_folder(&NewFolder, w, cx)).key("Ctrl+Shift+N").enabled(has_dir).icon("icons/folder-plus.svg"),
            item("New text document", |this: &mut Explorer, w, cx| this.new_text_file(w, cx)).enabled(has_dir).icon("icons/file-plus.svg"),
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
                for t in [ResizeTarget::Name, ResizeTarget::Date, ResizeTarget::Type, ResizeTarget::Size, ResizeTarget::Folder] {
                    this.autofit_column(t, cx);
                }
            }),
        ]
    }

    /// Double-click on a column divider: width that fits the visible values.
    pub fn autofit_column(&mut self, target: ResizeTarget, cx: &mut Context<Self>) {
        let t = self.tab();
        let scale = self.prefs(cx).text_size.rem_scale() / TextSize::Medium.rem_scale();
        if target == ResizeTarget::Name {
            let show_ext = self.prefs(cx).show_extensions;
            let longest = t.entries.iter().take(5000).map(|e| e.display_name(show_ext).chars().count()).max().unwrap_or(0).max(4);
            // Icon, gaps and padding besides the text.
            let w = (longest as f32 * 7.2 * scale + 64.).clamp(NAME_MIN, 1200.);
            self.update_prefs(cx, |p| p.col_name = w);
            return;
        }
        let header = match target {
            ResizeTarget::Name => return,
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
        // Estimate text width at the chosen text size, then add cell padding.
        let w = (longest as f32 * 6.6 * scale + 26.).clamp(60., 600.);
        self.update_prefs(cx, |p| match target {
            ResizeTarget::Date => p.col_date = w,
            ResizeTarget::Type => p.col_type = w,
            ResizeTarget::Size => p.col_size = w,
            ResizeTarget::Folder => p.col_folder = w,
            ResizeTarget::Sidebar | ResizeTarget::Name => {}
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
        let id = self.tabs.get(ix).map_or(0, |t| t.id);
        let pane = self.layout.pane_of(id).unwrap_or(self.layout.focused);
        let strip = self.layout.pane(pane).map(|p| p.tabs.clone()).unwrap_or_default();
        let (n, pos) = (strip.len(), strip.iter().position(|&t| t == id).unwrap_or(0));
        // Tab indices shift when tabs close, so the handlers look the tab up by id.
        let with = move |f: fn(&mut Explorer, usize, &mut Window, &mut Context<Explorer>)| {
            move |this: &mut Explorer, w: &mut Window, cx: &mut Context<Explorer>| {
                if let Some(ix) = this.tab_ix(id) {
                    f(this, ix, w, cx)
                }
            }
        };
        let mut items = vec![
            item("Duplicate tab", with(|this, ix, w, cx| this.duplicate_tab(ix, w, cx))).key("Ctrl+Shift+K"),
            item("New tab", |this: &mut Explorer, w, cx| this.new_tab(&NewTab, w, cx)).key("Ctrl+T"),
            MenuItem::Separator,
            item("Close tab", with(|this, ix, w, cx| this.close_tab_at(ix, w, cx))).key("Ctrl+W"),
            item("Close other tabs", with(|this, ix, w, cx| this.close_other_tabs(ix, false, w, cx))).enabled(n > 1),
            item("Close tabs to the right", with(|this, ix, w, cx| this.close_other_tabs(ix, true, w, cx))).enabled(pos + 1 < n),
            MenuItem::Separator,
            item("Reopen closed tab", |this: &mut Explorer, w, cx| this.reopen_closed_tab(&ReopenClosedTab, w, cx))
                .key("Ctrl+Shift+T")
                .enabled(!self.closed_tabs.is_empty()),
            MenuItem::Separator,
            item("Split right", move |this: &mut Explorer, w, cx| this.dock_tab(id, pane, Zone::Right, true, w, cx))
                .icon("icons/panel-right.svg")
                .enabled(self.layout.can_dock(pane, pane, Zone::Right, true).is_ok()),
            item("Split below", move |this: &mut Explorer, w, cx| this.dock_tab(id, pane, Zone::Bottom, true, w, cx))
                .icon("icons/panel-bottom.svg")
                .enabled(self.layout.can_dock(pane, pane, Zone::Bottom, true).is_ok()),
        ];
        for to in self.layout.leaves().into_iter().filter(|&p| p != pane) {
            let title = self.pane_active_ix(to).map(|ix| self.tabs[ix].location.title()).unwrap_or_default();
            items.push(item(format!("Move to pane {} ({title})", self.layout.number(to)), move |this: &mut Explorer, w, cx| {
                this.dock_tab(id, to, Zone::Center, false, w, cx)
            }));
        }
        items
    }

    pub fn view_menu(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let mut items = vec![MenuItem::Heading("Layout")];
        items.extend(self.view_modes_menu(cx));
        items.push(MenuItem::Separator);
        items.push(MenuItem::Heading("Panes"));
        items.push(
            item("Preview pane", |this: &mut Explorer, w, cx| this.toggle_preview(&TogglePreview, w, cx)).key("Alt+P").checked(p.preview_pane),
        );
        items.push(
            item("Details pane", |this: &mut Explorer, w, cx| this.toggle_details_pane(&ToggleDetailsPane, w, cx))
                .key("Alt+Shift+P")
                .checked(p.details_pane),
        );
        items.push(
            item("Command bar", |this: &mut Explorer, w, cx| this.toggle_command_bar(&ToggleCommandBar, w, cx))
                .key("Ctrl+Shift+B")
                .checked(p.show_command_bar),
        );
        items.push(MenuItem::Separator);
        items.push(MenuItem::Heading("Workspace"));
        items.extend(self.layout_items());
        items.push(MenuItem::Separator);
        items.extend(self.settings_items(cx));
        items
    }

    pub fn settings_items(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let mut items = vec![MenuItem::Heading("Show")];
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
        items.push(MenuItem::Heading("Hidden items"));
        items.push(
            item("Show hidden items", |this: &mut Explorer, w, cx| this.toggle_hidden(&ToggleHidden, w, cx))
                .key("Ctrl+H")
                .checked(p.show_hidden),
        );
        items.push(
            item("Show protected operating system files", |this: &mut Explorer, w, cx| this.toggle_protected(&ToggleProtected, w, cx))
                .checked(p.show_protected && p.show_hidden),
        );
        items
    }

    fn on_settings_filter_event(&mut self, _: &Entity<InputState>, event: &InputEvent, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(event, InputEvent::Change) {
            cx.notify();
        }
    }

    /// The lower-cased "Find a setting" text.
    pub fn settings_query(&self, cx: &App) -> String {
        self.settings_filter.read(cx).value().trim().to_lowercase()
    }

    /// Shows a Settings category (clearing the search, which spans every category).
    pub fn open_settings_page(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_page = id;
        if !self.settings_filter.read(cx).value().is_empty() {
            self.settings_filter.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.settings_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    pub fn toggle_settings_expander(&mut self, key: &'static str, cx: &mut Context<Self>) {
        if !self.settings_expanded.remove(key) {
            self.settings_expanded.insert(key);
        }
        cx.notify();
    }

    /// Opens the list of a Settings drop-down under it.
    pub fn open_settings_combo(&mut self, key: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let (label, items) = match key {
            "startup" => ("Open Folio to", self.startup_choices(cx)),
            "new-tab" => ("New tabs open to", self.new_tab_choices(cx)),
            "theme" => ("App theme", self.theme_choices(cx)),
            "text-size" => ("Text size", self.text_size_choices(cx)),
            "hotkey" => ("Quickdraw shortcut", self.hotkey_choices(cx)),
            "web-fallback" => ("Fallback web search", self.web_fallback_choices(cx)),
            _ => return,
        };
        let position = self.settings_anchors.borrow().get(key).map(|b| b.bottom_left() + point(px(0.), px(4.))).unwrap_or_default();
        self.open_menu(label, position, items, window, cx);
    }

    fn text_size_choices(&self, cx: &App) -> Vec<MenuItem> {
        let current = self.prefs(cx).text_size;
        TextSize::ALL
            .into_iter()
            .map(|size| {
                item(size.label(), move |this: &mut Explorer, _, cx| {
                    this.update_prefs(cx, |p| p.text_size = size);
                    this.announce(format!("Text size: {}", size.label()));
                })
                .checked(size == current)
            })
            .collect()
    }

    fn startup_choices(&self, cx: &App) -> Vec<MenuItem> {
        let current = cx.global::<Prefs>().startup.clone();
        let mut items: Vec<MenuItem> = [("Home", Startup::Home), ("This PC", Startup::ThisPc), ("Last location", Startup::LastLocation)]
            .into_iter()
            .map(|(label, s)| {
                let chosen = current == s;
                item(label, move |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.startup = s.clone())).checked(chosen)
            })
            .collect();
        let is_folder = matches!(current, Startup::Folder(_));
        items.push(
            item("A specific folder…", move |this: &mut Explorer, w, cx| {
                if !is_folder {
                    this.pick_setting_folder(FolderSetting::Startup, w, cx);
                }
            })
            .checked(is_folder),
        );
        items
    }

    fn new_tab_choices(&self, cx: &App) -> Vec<MenuItem> {
        let current = cx.global::<Prefs>().new_tab.clone();
        let mut items: Vec<MenuItem> =
            [("Current folder", NewTabTarget::CurrentFolder), ("Home", NewTabTarget::Home), ("This PC", NewTabTarget::ThisPc)]
                .into_iter()
                .map(|(label, t)| {
                    let chosen = current == t;
                    item(label, move |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.new_tab = t.clone())).checked(chosen)
                })
                .collect();
        let is_folder = matches!(current, NewTabTarget::Folder(_));
        items.push(
            item("A specific folder…", move |this: &mut Explorer, w, cx| {
                if !is_folder {
                    this.pick_setting_folder(FolderSetting::NewTab, w, cx);
                }
            })
            .checked(is_folder),
        );
        items
    }

    fn theme_choices(&self, cx: &App) -> Vec<MenuItem> {
        let theme = cx.global::<Prefs>().theme;
        [("Use system setting", ThemePref::System), ("Light", ThemePref::Light), ("Dark", ThemePref::Dark)]
            .into_iter()
            .map(|(label, t)| item(label, move |this: &mut Explorer, w, cx| this.set_theme(t, w, cx)).checked(theme == t))
            .collect()
    }

    fn hotkey_choices(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let current = crate::hotkey::Hotkey::parse(&p.hotkey).ok();
        let mut items: Vec<MenuItem> = HOTKEY_PRESETS
            .into_iter()
            .map(|preset| {
                let chosen = current.is_some() && current == crate::hotkey::Hotkey::parse(preset).ok();
                item(preset, move |this: &mut Explorer, _, cx| {
                    this.update_prefs(cx, |p| p.hotkey = preset.to_string());
                    crate::apply_hotkey(cx);
                    this.announce(format!("Quickdraw shortcut: {preset}"));
                })
                .checked(chosen)
            })
            .collect();
        if hotkey_is_custom(p) {
            items.push(MenuItem::Separator);
            items.push(item(format!("Custom (from settings.json): {}", p.hotkey), |_: &mut Explorer, _, _| {}).checked(true));
        }
        items
    }

    /// Shows Windows' folder picker (on its own thread) and stores the chosen folder.
    pub fn pick_setting_folder(&mut self, which: FolderSetting, window: &mut Window, cx: &mut Context<Self>) {
        let owner = win::native_window_id(window);
        let p = cx.global::<Prefs>();
        let (title, initial) = match which {
            FolderSetting::Startup => ("Choose the folder Folio opens to", match &p.startup {
                Startup::Folder(f) => Some(f.clone()),
                _ => None,
            }),
            FolderSetting::NewTab => ("Choose the folder new tabs open to", match &p.new_tab {
                NewTabTarget::Folder(f) => Some(f.clone()),
                _ => None,
            }),
            FolderSetting::Exclude => ("Choose a folder to leave out of Quickdraw", None),
        };
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(win::pick_folder(owner, title, initial.as_deref()));
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(dir)) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| match which {
                FolderSetting::Startup => this.update_prefs(cx, |p| p.startup = Startup::Folder(dir)),
                FolderSetting::NewTab => this.update_prefs(cx, |p| p.new_tab = NewTabTarget::Folder(dir)),
                FolderSetting::Exclude => {
                    if !cx.global::<Prefs>().index_excludes.iter().any(|x| fs::same_path_lexical(x, &dir)) {
                        this.toggle_search_exclude(dir, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn set_run_in_background(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.run_in_background = on);
        crate::apply_background_prefs(cx);
    }

    pub fn set_default_file_manager(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.default_file_manager = on);
        if let Err(e) = crate::apply_file_manager_pref(cx) {
            self.update_prefs(cx, |p| p.default_file_manager = !on);
            self.announce(e);
        }
    }

    pub fn set_dialog_jump(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.dialog_jump = on);
        crate::apply_background_prefs(cx);
    }

    pub fn set_start_with_windows(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.start_with_windows = on);
        crate::apply_background_prefs(cx);
    }

    pub(crate) fn index_roots(&self, prefs: &Prefs) -> Vec<PathBuf> {
        prefs.index_drives.clone().unwrap_or_else(|| {
            self.drives.iter().filter(|d| d.kind == fs::DriveKind::Fixed && d.connected).map(|d| d.root.clone()).collect()
        })
    }

    /// Adds or removes a drive from what Quickdraw indexes.
    pub fn toggle_index_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let mut roots = self.index_roots(cx.global::<Prefs>());
        if roots.iter().any(|x| fs::same_path_lexical(x, &root)) {
            roots.retain(|x| !fs::same_path_lexical(x, &root));
        } else {
            roots.push(root);
        }
        self.update_prefs(cx, |p| p.index_drives = Some(roots));
        crate::launcher::restart(cx);
    }

    pub fn set_tree_follow(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.tree_follow = on);
        self.reveal_in_tree(cx);
    }

    /// Turns "remember Peek's size" on or off (off forgets the saved size).
    pub fn set_peek_remember_size(&mut self, on: bool, cx: &mut Context<Self>) {
        let size = self.peek_user_size.map(|s| (f32::from(s.width), f32::from(s.height)));
        self.update_prefs(cx, |p| {
            p.peek_remember_size = on;
            p.peek_size = if on { size } else { None };
        });
    }

    pub fn reindex(&mut self, cx: &mut Context<Self>) {
        crate::launcher::reindex(cx);
        self.announce("Re-indexing");
        cx.notify();
    }

    /// Adds or removes a folder from the search index exclusions.
    pub fn toggle_search_exclude(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let was = cx.global::<Prefs>().index_excludes.iter().any(|x| fs::same_path_lexical(x, &dir));
        self.update_prefs(cx, |p| {
            if was {
                p.index_excludes.retain(|x| !fs::same_path_lexical(x, &dir));
            } else {
                p.index_excludes.push(dir.clone());
            }
        });
        self.announce(if was { format!("{} is back in Quickdraw", dir.display()) } else { format!("{} is left out of Quickdraw", dir.display()) });
        crate::launcher::restart(cx);
    }

    fn on_exclude_ext_input_event(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => self.add_search_exclude_exts(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        }
    }

    /// Leaves the extensions typed in Settings out of Quickdraw.
    pub fn add_search_exclude_exts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = crate::prefs::parse_extensions(&self.exclude_ext_input.read(cx).value());
        let new: Vec<String> = typed.into_iter().filter(|e| !cx.global::<Prefs>().index_exclude_exts.contains(e)).collect();
        self.exclude_ext_input.update(cx, |s, cx| s.set_value("", window, cx));
        if new.is_empty() {
            cx.notify();
            return;
        }
        let list = new.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(", ");
        self.update_prefs(cx, |p| p.index_exclude_exts.extend(new));
        self.announce(format!("{list} left out of Quickdraw"));
        crate::launcher::restart(cx);
    }

    /// Puts files with this extension back in Quickdraw.
    pub fn remove_search_exclude_ext(&mut self, ext: String, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.index_exclude_exts.retain(|e| *e != ext));
        self.announce(format!(".{ext} files are back in Quickdraw"));
        crate::launcher::restart(cx);
    }

    fn on_pill_search_event(&mut self, _: &Entity<InputState>, event: &InputEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let InputEvent::Change = event {
            cx.notify();
        }
    }

    /// Esc in a Settings pill search: empties it (the focused one).
    pub fn clear_pill_search(&mut self, _: &ClearPillSearch, window: &mut Window, cx: &mut Context<Self>) {
        for input in [self.exclude_ext_filter.clone(), self.exclude_name_filter.clone()] {
            if input.read(cx).focus_handle(cx).contains_focused(window, cx) {
                input.update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    fn on_exclude_name_input_event(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => self.add_search_exclude_names(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        }
    }

    /// Leaves every folder with the names typed in Settings out of Quickdraw, wherever it is.
    pub fn add_search_exclude_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = crate::prefs::parse_folder_names(&self.exclude_name_input.read(cx).value());
        let have = &cx.global::<Prefs>().index_exclude_names;
        let new: Vec<String> = typed.into_iter().filter(|n| !have.iter().any(|h| h.to_lowercase() == n.to_lowercase())).collect();
        self.exclude_name_input.update(cx, |s, cx| s.set_value("", window, cx));
        if new.is_empty() {
            cx.notify();
            return;
        }
        let list = new.join(", ");
        self.update_prefs(cx, |p| p.index_exclude_names.extend(new));
        self.announce(format!("Folders named {list} are left out of Quickdraw"));
        crate::launcher::restart(cx);
    }

    /// Puts folders with this name back in Quickdraw.
    pub fn remove_search_exclude_name(&mut self, name: String, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.index_exclude_names.retain(|n| *n != name));
        self.announce(format!("Folders named {name} are back in Quickdraw"));
        crate::launcher::restart(cx);
    }

    pub fn set_theme(&mut self, t: ThemePref, window: &mut Window, cx: &mut Context<Self>) {
        self.update_prefs(cx, |p| p.theme = t);
        crate::apply_theme(t, Some(window), cx);
        self.announce(format!("Theme: {t:?}"));
    }

    /// Right-click on a collection folder in the sidebar.
    pub fn pin_menu(&self, path: PathBuf, id: u64, cx: &App) -> Vec<MenuItem> {
        let (a, b, c, d, e) = (path.clone(), path.clone(), path.clone(), path.clone(), path.clone());
        let Some(w) = self.prefs(cx).collection(id) else { return Vec::new() };
        let pins = &w.folders;
        let i = pins.iter().position(|p| *p == path);
        let n = pins.len();
        let file = w.is_file(&path);
        let mut items = if file {
            vec![
                item("Open", move |this: &mut Explorer, _, _| this.launch(a.clone())).bold(),
                item("Open with…", move |this: &mut Explorer, _, _| this.open_with(b.clone())).icon("icons/external-link.svg"),
                item("Open file location", move |this: &mut Explorer, w, cx| this.open_containing_folder(c.clone(), w, cx))
                    .icon("icons/folder-open.svg")
                    .key("Middle-click"),
                MenuItem::Separator,
            ]
        } else {
            vec![
                item("Open", move |this: &mut Explorer, w, cx| this.open_collection_folder(Location::Dir(a.clone()), w, cx)),
                item("Open in new tab", move |this: &mut Explorer, w, cx| this.open_tab_at(Location::Dir(b.clone()), w, cx)).key("Middle-click"),
                item("Open in new window", move |_: &mut Explorer, _, cx| crate::open_window(Location::Dir(c.clone()), None, cx)),
                MenuItem::Separator,
            ]
        };
        if let Some(i) = i {
            items.push(item("Move up", move |this: &mut Explorer, _, cx| this.move_pin(id, i, i.saturating_sub(1), cx)).key("Alt+Shift+Up").enabled(i > 0));
            items.push(item("Move down", move |this: &mut Explorer, _, cx| this.move_pin(id, i, i + 1, cx)).key("Alt+Shift+Down").enabled(i + 1 < n));
            items.push(MenuItem::Separator);
        }
        let (f, name) = (path.clone(), w.name.clone());
        items.push(item("Add to another collection…", move |this: &mut Explorer, w, cx| this.open_add_picker(vec![(f.clone(), file)], w, cx)).icon("icons/layers.svg"));
        items.push(item(format!("Remove from {name}"), move |this: &mut Explorer, _, cx| this.remove_from_collection(id, d.clone(), cx)));
        items.push(MenuItem::Separator);
        items.push(item("Properties", move |this: &mut Explorer, w, cx| this.show_properties(vec![e.clone()], w, cx)));
        items
    }

    pub fn tabs_menu(&self) -> Vec<MenuItem> {
        let active = self.tab().id;
        let mut items: Vec<MenuItem> = self
            .layout
            .focused_pane()
            .tabs
            .iter()
            .filter_map(|&id| self.tab_ix(id))
            .map(|i| {
                let id = self.tabs[i].id;
                item(self.tabs[i].location.title(), move |this: &mut Explorer, w, cx| {
                    if let Some(ix) = this.tab_ix(id) {
                        this.activate_tab(ix, w, cx)
                    }
                })
                .checked(id == active)
            })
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

    // ---- collections --------------------------------------------------------------------------------

    /// Points collection items at their new paths after Folio renamed or moved them (`(from, to)`
    /// pairs; items inside a moved folder follow too). Settings are only written if something changed.
    pub fn follow_moves(&mut self, moves: &[(PathBuf, PathBuf)], cx: &mut Context<Self>) {
        let moves: Vec<(PathBuf, PathBuf)> = moves.iter().filter(|(from, _)| self.prefs(cx).collections_under(from)).cloned().collect();
        if moves.is_empty() {
            return;
        }
        self.update_prefs(cx, |p| {
            for (from, to) in &moves {
                p.retarget_collections(from, to);
            }
        });
    }

    /// The collections shown in the sidebar, in order.
    pub fn shown_collections<'a>(&self, cx: &'a App) -> impl Iterator<Item = &'a crate::prefs::Collection> {
        cx.global::<Prefs>().collections.iter().filter(|w| !w.hidden)
    }

    /// The collection's colour for the UI, if it has one.
    pub fn collection_tint(w: &crate::prefs::Collection) -> Option<Hsla> {
        w.rgb().map(|c| rgb(c).into())
    }

    /// Checks on a worker thread whether every collection's local folders exist, so the
    /// sidebar can dim missing ones without touching the disk while drawing. Shares aren't
    /// checked (a dead server can take many seconds to answer). `force`: check even if the
    /// folders didn't change (a drive came or went).
    pub fn check_collection_folders(&mut self, force: bool, cx: &App) {
        let mut folders: Vec<PathBuf> = Vec::new();
        for w in &cx.global::<Prefs>().collections {
            for f in &w.folders {
                if fs::unc_server(f).is_none() && !folders.contains(f) {
                    folders.push(f.clone());
                }
            }
        }
        if !force && folders == self.checked_folders {
            return;
        }
        self.checked_folders = folders.clone();
        if folders.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let status = folders.into_iter().map(|f| {
                let ok = f.exists();
                (f, ok)
            }).collect();
            let _ = tx.send(Msg::FolderStatus(status));
        });
    }

    /// False only for a local folder known to be missing (unknown and shares count as available).
    pub fn folder_missing(&self, p: &Path) -> bool {
        self.folder_available.get(p) == Some(&false)
    }

    /// Colour and icon choices for a collection: a row of swatches and a grid of icons.
    pub fn collection_look_menu(&self, id: u64, cx: &App) -> Vec<MenuItem> {
        let Some(w) = cx.global::<Prefs>().collection(id) else { return Vec::new() };
        let mut items = vec![MenuItem::Heading("Colour")];
        items.push(cell("No colour", None, None, None, w.rgb().is_none(), move |this: &mut Explorer, _, cx| this.set_collection_look(id, Some(None), None, cx)));
        for (name, c) in crate::prefs::COLLECTION_COLORS {
            let chosen = w.color.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(name));
            items.push(cell(name, Some(rgb(c).into()), None, None, chosen, move |this: &mut Explorer, _, cx| {
                this.set_collection_look(id, Some(Some(name.to_string())), None, cx)
            }));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::Heading("Icon"));
        let current = w.icon_path();
        let tint = Self::collection_tint(w);
        for (name, path, label) in crate::prefs::COLLECTION_ICONS {
            items.push(cell(label, None, Some(path), tint, path == current, move |this: &mut Explorer, _, cx| {
                this.set_collection_look(id, None, Some(Some(name.to_string())), cx)
            }));
        }
        items
    }

    pub fn open_collection_look_menu(&mut self, id: u64, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.collection_look_menu(id, cx);
        self.open_menu("Collection colour and icon", position, items, window, cx);
    }

    pub fn set_collection_look(&mut self, id: u64, color: Option<Option<String>>, icon: Option<Option<String>>, cx: &mut Context<Self>) {
        let mut ok = false;
        self.update_prefs(cx, |p| ok = p.set_collection_look(id, color.clone(), icon.clone()));
        if ok {
            let what = match (&color, &icon) {
                (Some(Some(c)), _) => format!("Colour: {c}"),
                (Some(None), _) => "No colour".to_string(),
                (_, Some(Some(i))) => format!("Icon: {i}"),
                _ => "Default icon".to_string(),
            };
            self.announce(what);
        }
    }

    /// Collapses or expands a collection's sidebar section (in every window).
    pub fn toggle_collection_collapsed(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(w) = self.prefs(cx).collection(id) else { return };
        let (name, now) = (w.name.clone(), !w.collapsed);
        self.update_prefs(cx, |p| {
            if let Some(w) = p.collection_mut(id) {
                w.collapsed = now;
            }
        });
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        self.announce(format!("{name} {}", if now { "collapsed" } else { "expanded" }));
    }

    /// Hides a collection from the sidebar, or shows it again (in every window).
    pub fn set_collection_hidden(&mut self, id: u64, hidden: bool, cx: &mut Context<Self>) {
        let Some(name) = self.prefs(cx).collection(id).map(|w| w.name.clone()) else { return };
        self.update_prefs(cx, |p| {
            if let Some(w) = p.collection_mut(id) {
                w.hidden = hidden;
            }
        });
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        self.announce(if hidden {
            format!("{name} hidden from the sidebar. Show it again in Settings, Collections")
        } else {
            format!("{name} shown in the sidebar")
        });
    }

    /// Shows a collection's folders in the sidebar (unhidden, expanded) and scrolls to it.
    pub fn reveal_collection(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(w) = self.prefs(cx).collection(id) else {
            self.announce("That collection no longer exists");
            return;
        };
        let (name, n) = (w.name.clone(), w.folders.len());
        if w.hidden || w.collapsed {
            self.update_prefs(cx, |p| {
                if let Some(w) = p.collection_mut(id) {
                    w.hidden = false;
                    w.collapsed = false;
                }
            });
        }
        if let Some(pos) = self.sidebar_targets(cx).iter().position(|t| t.collection == id) {
            self.sidebar_cursor = pos;
        }
        self.sidebar_reveal.set(Some(id));
        self.announce(format!("Collection {name}, {}", items_text(n)));
        cx.notify();
    }

    /// The menu of a collection's sidebar heading (its ⋯ button or a right-click).
    pub fn collection_menu(&self, id: u64, cx: &App) -> Vec<MenuItem> {
        let Some(w) = self.prefs(cx).collection(id) else { return Vec::new() };
        let has_folders = w.folders.len() > w.files.len();
        let mut items = vec![
            item("Open all in tabs", move |this: &mut Explorer, w, cx| this.open_collection_tabs(id, w, cx)).icon("icons/panel-top.svg").enabled(has_folders),
            item(if w.collapsed { "Expand" } else { "Collapse" }, move |this: &mut Explorer, _, cx| this.toggle_collection_collapsed(id, cx)),
            item("Hide from sidebar", move |this: &mut Explorer, _, cx| this.set_collection_hidden(id, true, cx)).icon("icons/eye-off.svg"),
            MenuItem::Separator,
            item("Rename…", move |this: &mut Explorer, w, cx| this.prompt_rename_collection(id, w, cx)).icon("icons/pencil.svg"),
            item("Colour and icon…", move |this: &mut Explorer, w, cx| {
                let at = this.menu_anchor;
                this.open_collection_look_menu(id, at, w, cx)
            })
            .icon("icons/palette.svg"),
            item("New collection…", |this: &mut Explorer, w, cx| this.prompt_new_collection(Vec::new(), w, cx)).icon("icons/plus.svg"),
            item("Manage collections…", |this: &mut Explorer, w, cx| this.manage_collections(w, cx)).icon("icons/settings.svg"),
        ];
        if self.prefs(cx).collections.len() > 1 {
            items.push(MenuItem::Separator);
            items.push(item("Delete…", move |this: &mut Explorer, w, cx| this.confirm_delete_collection(id, w, cx)).icon("icons/trash.svg").danger());
        }
        items
    }

    pub fn open_collection_menu(&mut self, id: u64, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.collection_menu(id, cx);
        self.open_menu("Collection", position, items, window, cx);
    }

    /// The "Add to collection" picker: checked where every path is already in; picking toggles.
    pub fn add_to_collection_menu(&self, paths: AddItems, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let mut items = vec![MenuItem::Heading("Add to collection")];
        for w in &p.collections {
            let id = w.id;
            let all_in = paths.iter().all(|(x, _)| p.in_collection(id, x));
            let paths = paths.clone();
            items.push(
                item(w.name.clone(), move |this: &mut Explorer, _, cx| this.toggle_in_collection(id, paths.clone(), cx))
                    .icon(w.icon_path())
                    .tint(Self::collection_tint(w))
                    .checked(all_in),
            );
        }
        items.push(MenuItem::Separator);
        items.push(item("New collection…", move |this: &mut Explorer, w, cx| this.prompt_new_collection(paths.clone(), w, cx)).icon("icons/plus.svg"));
        items
    }

    /// Opens the picker where the menu that offered it was.
    pub fn open_add_picker(&mut self, paths: AddItems, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.add_to_collection_menu(paths, cx);
        let position = self.menu_anchor;
        self.open_menu("Add to collection", position, items, window, cx);
    }

    /// Adds `paths` to a collection, or removes them if they're all in it already.
    pub fn toggle_in_collection(&mut self, id: u64, paths: AddItems, cx: &mut Context<Self>) {
        let p = self.prefs(cx);
        let Some(name) = p.collection(id).map(|w| w.name.clone()) else {
            self.announce("That collection no longer exists");
            return;
        };
        let all_in = paths.iter().all(|(x, _)| p.in_collection(id, x));
        self.update_prefs(cx, |p| {
            for (x, file) in &paths {
                if all_in {
                    p.remove_from_collection(id, x);
                } else {
                    p.add_item(id, x, *file);
                }
            }
        });
        let what = match paths.as_slice() {
            [(one, _)] => folder_label(one),
            many => items_text(many.len()),
        };
        self.announce(if all_in { format!("Removed {what} from {name}") } else { format!("Added {what} to {name}") });
    }

    /// Adds files and folders to a collection (dropped on its heading). Already-there ones are skipped.
    pub fn add_dropped_to_collection(&mut self, id: u64, paths: AddItems, cx: &mut Context<Self>) {
        let Some(name) = self.prefs(cx).collection(id).map(|w| w.name.clone()) else { return };
        let mut added = 0;
        self.update_prefs(cx, |p| {
            for (x, file) in &paths {
                if p.add_item(id, x, *file) {
                    added += 1;
                }
            }
        });
        self.announce(match added {
            0 => format!("Already in {name}"),
            n => format!("Added {} to {name}", items_text(n)),
        });
    }

    pub fn remove_from_collection(&mut self, id: u64, path: PathBuf, cx: &mut Context<Self>) {
        let Some(name) = self.prefs(cx).collection(id).map(|w| w.name.clone()) else { return };
        self.update_prefs(cx, |p| {
            p.remove_from_collection(id, &path);
        });
        let max = self.sidebar_targets(cx).len().saturating_sub(1);
        self.sidebar_cursor = self.sidebar_cursor.min(max);
        self.announce(format!("Removed {} from {name}", folder_label(&path)));
    }

    /// Opens every folder of a collection (files are skipped) in new tabs after the existing
    /// ones, then shows the first. Paths aren't probed: a tab that can't load says so.
    pub fn open_collection_tabs(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let folders = self.prefs(cx).collection(id).map(|w| w.only_folders()).unwrap_or_default();
        if folders.is_empty() {
            self.announce("This collection has no folders to open");
            return;
        }
        let first = self.tabs.len();
        for f in &folders {
            self.open_tab_background(Location::Dir(f.clone()), cx);
        }
        self.activate_tab(first, window, cx);
        let n = folders.len();
        self.announce(format!("Opened {n} tab{}", if n == 1 { "" } else { "s" }));
    }

    pub fn manage_collections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
        self.open_settings_page("collections", window, cx);
    }

    pub fn move_collection(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let mut moved = false;
        self.update_prefs(cx, |p| moved = p.move_collection(from, to));
        if moved {
            let p = self.prefs(cx);
            let name = p.collections[to].name.clone();
            let n = p.collections.len();
            self.announce(format!("Moved {name} to position {} of {n}", to + 1));
        }
    }

    /// Moves a folder within any collection (from Settings).
    pub fn move_collection_folder(&mut self, id: u64, from: usize, to: usize, cx: &mut Context<Self>) {
        let mut moved = false;
        self.update_prefs(cx, |p| moved = p.move_in_collection(id, from, to));
        if moved {
            if let Some(f) = self.prefs(cx).collection(id).and_then(|w| w.folders.get(to)) {
                let name = folder_label(f);
                self.announce(format!("Moved {name} to position {}", to + 1));
            }
        }
    }

    /// Asks before deleting a collection (never the last one; folders on disk aren't touched).
    pub fn confirm_delete_collection(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.prefs(cx);
        if p.collections.len() <= 1 {
            self.announce("The last collection can't be deleted");
            return;
        }
        let Some(w) = p.collection(id) else { return };
        let (name, n) = (w.name.clone(), w.folders.len());
        let gone = name.clone();
        let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            let mut deleted = false;
            this.update_prefs(cx, |p| deleted = p.delete_collection(id));
            if deleted {
                this.announce(format!("Deleted collection {gone}"));
            }
        });
        self.open_modal(
            Modal::Confirm {
                title: format!("Delete collection “{name}”?"),
                cancel: "Cancel".into(),
                detail: None,
                message: format!(
                    "Its {} will no longer be listed in it. The files and folders themselves aren't changed, and other collections keep theirs.",
                    items_text(n)
                ),
                confirm: "Delete collection".into(),
                danger: true,
                on_confirm,
            },
            window,
            cx,
        );
    }

    /// Adds a folder chosen in Windows' folder picker to a collection (from Settings).
    pub fn pick_collection_folder(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let owner = win::native_window_id(window);
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(win::pick_folder(owner, "Choose a folder to add to the collection", None));
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(dir)) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.prefs(cx).collection(id).is_some_and(|_| !this.prefs(cx).in_collection(id, &dir)) {
                    this.toggle_in_collection(id, vec![(dir, false)], cx);
                }
            });
        })
        .detach();
    }

    /// Adds a file chosen in Windows' file picker to a collection (from Settings).
    pub fn pick_collection_file(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let owner = win::native_window_id(window);
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(win::pick_file(owner, "Choose a file to add to the collection"));
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(file)) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.prefs(cx).collection(id).is_some_and(|_| !this.prefs(cx).in_collection(id, &file)) {
                    this.toggle_in_collection(id, vec![(file, true)], cx);
                }
            });
        })
        .detach();
    }

    pub fn prompt_new_collection(&mut self, add: AddItems, window: &mut Window, cx: &mut Context<Self>) {
        self.open_collection_name(None, add, String::new(), window, cx);
    }

    pub fn prompt_rename_collection(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.prefs(cx).collection(id).map(|w| w.name.clone()) else { return };
        self.open_collection_name(Some(id), Vec::new(), name, window, cx);
    }

    fn open_collection_name(&mut self, target: Option<u64>, add: AddItems, initial: String, window: &mut Window, cx: &mut Context<Self>) {
        let len = initial.len();
        self.collection_input.update(cx, |s, cx| {
            s.set_value(initial, window, cx);
            s.set_selected_range(0..len, cx);
        });
        self.open_modal(Modal::CollectionName { target, add, error: None }, window, cx);
        self.collection_input.update(cx, |s, cx| s.focus(window, cx));
    }

    fn on_collection_input_event(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => self.submit_collection_name(window, cx),
            InputEvent::Change => {
                let value = self.collection_input.read(cx).value().to_string();
                if let Some(Modal::CollectionName { target, error, .. }) = &self.modal {
                    // An empty box isn't an error until the user tries to submit it.
                    let now = if value.trim().is_empty() { None } else { cx.global::<Prefs>().validate_collection_name(&value, *target).err() };
                    if now != *error {
                        if let Some(Modal::CollectionName { error, .. }) = &mut self.modal {
                            *error = now;
                        }
                        cx.notify();
                    }
                }
            }
            _ => {}
        }
    }

    pub fn cancel_collection_name(&mut self, _: &CancelCollectionName, window: &mut Window, cx: &mut Context<Self>) {
        self.close_modal(window, cx);
    }

    /// Creates or renames the collection named in the dialog (keeps it open on a bad name).
    pub fn submit_collection_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::CollectionName { target, add, .. }) = &self.modal else { return };
        let (target, add) = (*target, add.clone());
        let value = self.collection_input.read(cx).value().to_string();
        let name = match self.prefs(cx).validate_collection_name(&value, target) {
            Ok(name) => name,
            Err(e) => {
                if let Some(Modal::CollectionName { error, .. }) = &mut self.modal {
                    *error = Some(e.clone());
                }
                self.announce(e);
                cx.notify();
                return;
            }
        };
        self.modal = None;
        window.focus(&self.list_focus, cx);
        match target {
            None => {
                let mut id = 0;
                let n = add.len();
                self.update_prefs(cx, |p| {
                    id = p.create_collection(&name, Vec::new());
                    for (x, file) in &add {
                        p.add_item(id, x, *file);
                    }
                });
                self.settings_collection = id;
                self.announce(if n == 0 { format!("Created collection {name}") } else { format!("Created collection {name} with {}", items_text(n)) });
            }
            Some(id) => {
                let mut ok = false;
                self.update_prefs(cx, |p| ok = p.rename_collection(id, &name));
                self.announce(if ok { format!("Renamed collection to {name}") } else { "That collection no longer exists".into() });
            }
        }
        cx.notify();
    }

    // ---- Quickdraw web searches (Settings) -----------------------------------------------------------

    pub fn prompt_new_web_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_web_provider(None, crate::web::WebProvider::default(), window, cx);
    }

    pub fn prompt_edit_web_provider(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.prefs(cx).web_provider(id).cloned() else { return };
        self.open_web_provider(Some(id), p, window, cx);
    }

    fn open_web_provider(&mut self, target: Option<u64>, p: crate::web::WebProvider, window: &mut Window, cx: &mut Context<Self>) {
        for (input, value) in [(&self.web_title_input, p.title), (&self.web_keyword_input, p.keyword), (&self.web_url_input, p.url)] {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        self.open_modal(Modal::WebProvider { target, icon: p.icon, enabled: p.enabled, error: None }, window, cx);
        self.web_title_input.update(cx, |s, cx| {
            s.select_all(window, cx);
            s.focus(window, cx);
        });
    }

    /// The provider as typed in the dialog (not yet validated).
    fn web_provider_draft(&self, cx: &App) -> Option<crate::web::WebProvider> {
        let Some(Modal::WebProvider { target, icon, enabled, .. }) = &self.modal else { return None };
        Some(crate::web::WebProvider {
            id: target.unwrap_or(0),
            title: self.web_title_input.read(cx).value().to_string(),
            keyword: self.web_keyword_input.read(cx).value().to_string(),
            url: self.web_url_input.read(cx).value().to_string(),
            icon: icon.clone(),
            enabled: *enabled,
        })
    }

    /// Whether every field of the web search dialog has something in it.
    pub fn web_fields_filled(&self, cx: &App) -> bool {
        [&self.web_title_input, &self.web_keyword_input, &self.web_url_input].iter().all(|i| !i.read(cx).value().trim().is_empty())
    }

    fn on_web_input_event(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => self.submit_web_provider(window, cx),
            InputEvent::Change => {
                let Some(draft) = self.web_provider_draft(cx) else { return };
                let Some(Modal::WebProvider { target, error, .. }) = &self.modal else { return };
                // Blank fields aren't an error until the user tries to save.
                let now = if self.web_fields_filled(cx) { self.prefs(cx).validate_web_provider(&draft, *target).err() } else { None };
                if now != *error {
                    if let Some(Modal::WebProvider { error, .. }) = &mut self.modal {
                        *error = now;
                    }
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn web_fields(&self) -> [&Entity<InputState>; 3] {
        [&self.web_title_input, &self.web_keyword_input, &self.web_url_input]
    }

    /// Tab / Shift+Tab move between the dialog's text fields.
    fn step_web_field(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let fields = self.web_fields().map(|f| f.clone());
        let at = fields.iter().position(|f| f.read(cx).focus_handle(cx).is_focused(window)).unwrap_or(0);
        let next = if forward { (at + 1) % 3 } else { (at + 2) % 3 };
        fields[next].update(cx, |s, cx| {
            s.select_all(window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub fn web_field_next(&mut self, _: &WebFieldNext, window: &mut Window, cx: &mut Context<Self>) {
        self.step_web_field(true, window, cx);
    }

    pub fn web_field_prev(&mut self, _: &WebFieldPrev, window: &mut Window, cx: &mut Context<Self>) {
        self.step_web_field(false, window, cx);
    }

    /// Changes the dialog's icon or Enabled box.
    pub fn set_web_dialog(&mut self, icon: Option<crate::web::ProviderIcon>, enabled: Option<bool>, cx: &mut Context<Self>) {
        if let Some(Modal::WebProvider { icon: i, enabled: e, .. }) = &mut self.modal {
            if let Some(icon) = icon {
                *i = icon;
            }
            if let Some(enabled) = enabled {
                *e = enabled;
            }
            cx.notify();
        }
    }

    /// Picks an image file as the dialog's icon.
    pub fn pick_web_icon_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = win::native_window_id(window);
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(win::pick_file(owner, "Choose an image for the web search"));
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(file)) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if crate::web::is_icon_file(&file) {
                    this.set_web_dialog(Some(crate::web::ProviderIcon::File(file)), None, cx);
                } else {
                    let text = format!("Choose an image: {}.", crate::web::ICON_EXTENSIONS.map(|e| format!(".{e}")).join(", "));
                    if let Some(Modal::WebProvider { error, .. }) = &mut this.modal {
                        *error = Some(text.clone());
                    }
                    this.announce(text);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Saves the dialog's provider (keeps the dialog open while something is wrong).
    pub fn submit_web_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.web_provider_draft(cx) else { return };
        let mut result = Err(String::new());
        cx.update_global::<Prefs, _>(|p, _| result = p.save_web_provider(&draft));
        match result {
            Ok(_) => {
                cx.global::<Prefs>().save();
                self.modal = None;
                window.focus(&self.list_focus, cx);
                let title = draft.title.trim();
                self.announce(if draft.id == 0 { format!("Added web search {title}") } else { format!("Saved web search {title}") });
            }
            Err(e) => {
                if let Some(Modal::WebProvider { error, .. }) = &mut self.modal {
                    *error = Some(e.clone());
                }
                self.announce(e);
            }
        }
        cx.notify();
    }

    pub fn set_web_provider_enabled(&mut self, id: u64, enabled: bool, cx: &mut Context<Self>) {
        let Some(title) = self.prefs(cx).web_provider(id).map(|p| p.title.clone()) else { return };
        self.update_prefs(cx, |p| {
            p.set_web_provider_enabled(id, enabled);
        });
        self.announce(format!("{title} {}", if enabled { "on" } else { "off" }));
    }

    pub fn move_web_provider(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let mut moved = false;
        self.update_prefs(cx, |p| moved = p.move_web_provider(from, to));
        if moved {
            if let Some(title) = self.prefs(cx).web_providers.get(to).map(|p| p.title.clone()) {
                self.announce(format!("Moved {title} to position {}", to + 1));
            }
        }
    }

    pub fn confirm_delete_web_provider(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.prefs(cx).web_provider(id) else { return };
        let (title, keyword) = (p.title.clone(), p.keyword.clone());
        let gone = title.clone();
        let on_confirm: Handler = Rc::new(move |this: &mut Explorer, _w: &mut Window, cx: &mut Context<Explorer>| {
            let mut deleted = false;
            this.update_prefs(cx, |p| deleted = p.delete_web_provider(id));
            if deleted {
                this.announce(format!("Deleted web search {gone}"));
            }
        });
        self.open_modal(
            Modal::Confirm {
                title: format!("Delete web search “{title}”?"),
                cancel: "Cancel".into(),
                detail: None,
                message: format!("Typing “{keyword}” in Quickdraw will no longer search {title}."),
                confirm: "Delete".into(),
                danger: true,
                on_confirm,
            },
            window,
            cx,
        );
    }

    fn web_fallback_choices(&self, cx: &App) -> Vec<MenuItem> {
        let p = cx.global::<Prefs>();
        let current = p.web_fallback;
        let mut items = vec![item("Off", |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.web_fallback = None)).checked(current.is_none())];
        for w in p.web_providers.iter().filter(|w| w.enabled) {
            let id = w.id;
            items.push(item(w.title.clone(), move |this: &mut Explorer, _, cx| this.update_prefs(cx, |p| p.web_fallback = Some(id))).checked(current == Some(id)));
        }
        items
    }

    // ---- dialogs -----------------------------------------------------------------------------------

    pub fn open_modal(&mut self, modal: Modal, window: &mut Window, cx: &mut Context<Self>) {
        let label = match &modal {
            Modal::Confirm { title, message, .. } => format!("{title} {message}"),
            Modal::Properties(p) => format!("Properties: {}", p.title),
            Modal::History => format!("Operation history, {} entries", self.history.len()),
            Modal::Results { title, .. } => title.clone(),
            Modal::CollectionName { target: None, .. } => "New collection. Type a name and press Enter.".into(),
            Modal::CollectionName { .. } => "Rename collection. Type a name and press Enter.".into(),
            Modal::WebProvider { target: None, .. } => "Add web search. Type a title, keyword and search address.".into(),
            Modal::WebProvider { .. } => "Edit web search.".into(),
        };
        self.menu = None;
        self.modal = Some(modal);
        self.announce(label);
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.modal.take() {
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
                rows.push(("Status".into(), "Loading properties...".into()));
                let (tx, cancel, path, title) = (self.tx.clone(), cancel.clone(), path.clone(), title.clone());
                std::thread::spawn(move || {
                    let mut rows = Vec::new();
                    let mut needs_stats = false;
                    match std::fs::metadata(&path) {
                        Ok(md) => {
                            let is_dir = md.is_dir();
                            rows.push(("Type".into(), fs::kind_for(&title, is_dir)));
                            rows.push(("Location".into(), path.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                            if is_dir {
                                needs_stats = true;
                            } else {
                                rows.push(("Size".into(), fs::size_with_bytes(md.len())));
                            }
                            let t = |r: std::io::Result<std::time::SystemTime>| r.map(fs::format_time).unwrap_or_else(|_| "—".into());
                            rows.push(("Created".into(), t(md.created())));
                            rows.push(("Modified".into(), t(md.modified())));
                            rows.push(("Accessed".into(), t(md.accessed())));
                            let a = fs::attributes(&std::fs::symlink_metadata(&path).unwrap_or(md));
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
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = tx.send(Msg::PropsRows { key, rows, needs_stats });
                    if needs_stats {
                        let stats = fs::tree_stats(&path, &cancel);
                        if !cancel.load(Ordering::Relaxed) {
                            let _ = tx.send(Msg::PropsStats { key, stats });
                        }
                    }
                });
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
            self.announce(e);
        }
    }

    // ---- resizing --------------------------------------------------------------------------------

    pub fn start_resize(&mut self, target: ResizeTarget, x: Pixels, cx: &mut Context<Self>) {
        let p = self.prefs(cx);
        let start_value = match target {
            ResizeTarget::Sidebar => p.sidebar_width,
            // Start from the width on screen (it may be narrower than the saved one).
            ResizeTarget::Name => self.columns(cx).name,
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
            // Like Explorer: a divider sits on its column's right edge, so dragging right
            // widens that column and the columns after it move along.
            ResizeTarget::Name => (r.start_value + dx).clamp(NAME_MIN, 1200.),
            _ => (r.start_value + dx).clamp(60., 600.),
        };
        cx.update_global::<Prefs, _>(|p, _| match target {
            ResizeTarget::Sidebar => p.sidebar_width = v,
            ResizeTarget::Name => p.col_name = v,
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

/// How a new drive list differs from the old one: `(roots or connected states changed,
/// anything This PC shows changed)`. Free space alone only counts for the second.
fn drives_changed(old: &[DriveInfo], new: &[DriveInfo]) -> (bool, bool) {
    let roots = old.len() != new.len() || old.iter().zip(new).any(|(a, b)| a.root != b.root || a.connected != b.connected);
    let shown = roots
        || old.iter().zip(new).any(|(a, b)| {
            a.label != b.label || a.kind != b.kind || a.total != b.total || a.free != b.free || a.remote != b.remote
        });
    (roots, shown)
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
    static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(path) = history_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string(records) {
        // A temp name of its own, so two writers never share (and clobber) one staging file.
        let n = SAVES.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.{}.{n}.tmp", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// Most History keeps.
const HISTORY_LIMIT: usize = 50;

/// `newer` first, then the records of `older` it doesn't already have (same title and
/// time), capped at `HISTORY_LIMIT`.
fn merge_history(newer: &[HistoryRecord], older: Vec<HistoryRecord>) -> Vec<HistoryRecord> {
    let mut out = newer.to_vec();
    out.truncate(HISTORY_LIMIT);
    out.extend(older.into_iter().filter(|r| !newer.iter().any(|h| h.title == r.title && h.when == r.when)));
    out.truncate(HISTORY_LIMIT);
    out
}

/// A window's History to merge into `history.json`; the merged list goes back on `reply`.
struct HistoryJob {
    records: Vec<HistoryRecord>,
    reply: mpsc::Sender<Msg>,
}

/// Merges and saves History on one worker thread shared by every window, so saves never
/// block the UI and never race each other on `history.json`. Queued saves are folded into
/// a single read and write (every window's records are kept, not just the latest one's).
fn persist_history(records: Vec<HistoryRecord>, reply: mpsc::Sender<Msg>) {
    static WRITER: std::sync::OnceLock<std::sync::Mutex<mpsc::Sender<HistoryJob>>> = std::sync::OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<HistoryJob>();
        let _ = std::thread::Builder::new().name("folio-history".into()).spawn(move || {
            while let Ok(first) = rx.recv() {
                let mut jobs = vec![first];
                jobs.extend(rx.try_iter());
                let mut merged = load_history();
                for job in &jobs {
                    merged = merge_history(&job.records, merged);
                }
                save_history(&merged);
                for job in jobs {
                    let _ = job.reply.send(Msg::HistorySaved(merged.clone()));
                }
            }
        });
        std::sync::Mutex::new(tx)
    });
    if let Ok(tx) = writer.lock() {
        let _ = tx.send(HistoryJob { records, reply });
    }
}

/// Case-insensitive key for comparing paths without touching the disk (no link
/// resolution, so a dead network share can't stall it): `.`/`..` resolved, `/` as `\`,
/// no `\\?\` prefix and no trailing separator.
/// The hint for a file drag over a folder with Ctrl/Shift as given, reusing `cache` when
/// nothing changed and leaving the result there for the drop (`shown_drop`).
fn drop_hint_for(hover: &HoverDrop, ctrl: bool, shift: bool, cache: &mut Option<HintCache>) -> DropHint {
    let HoverDrop { sources, dest, position, external } = hover;
    let keys = (ctrl, shift, *external);
    let result = match cache {
        Some((p, k, id, r)) if p == dest && *k == keys && *id == sources.id => r.clone(),
        _ => {
            let r = Explorer::drop_kind_for(sources, dest, *external, ctrl, shift);
            *cache = Some((dest.clone(), keys, sources.id, r.clone()));
            r
        }
    };
    let name = dest.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| fs::drive_label(dest));
    let (text, ok) = match result {
        Ok(Kind::Copy) => (format!("Copy to {name}"), true),
        Ok(_) => (format!("Move to {name}"), true),
        Err(e) => (e, false),
    };
    DropHint { target: dest.clone(), text, ok, position: *position }
}

/// What the last hint showed for dropping drag `id` on `dest`, if it was for that target:
/// the drop does exactly that, even if a key changed at the same instant as the release.
fn shown_drop(cache: Option<HintCache>, dest: &Path, id: u64) -> Option<Result<Kind, String>> {
    match cache {
        Some((p, _, cached, r)) if p == dest && cached == id => Some(r),
        _ => None,
    }
}

/// Index of the tab that shows what an operation into `dest_key` (a `lexical_key`) brought:
/// the tab it was started from or dropped on, if it still exists and still shows that folder.
fn arrival_tab(tabs: &[Tab], receiver: Option<u64>, dest_key: &str) -> Option<usize> {
    let receiver = receiver?;
    tabs.iter().position(|t| t.id == receiver && t.location.dir().is_some_and(|d| lexical_key(d) == dest_key))
}

pub(crate) fn lexical_key(p: &Path) -> String {
    let s = fs::normalize(p).to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or(s);
    let s = s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s);
    s.trim_end_matches('\\').to_lowercase()
}

/// `key` is `ancestor` or inside it (both from `lexical_key`).
pub(crate) fn key_within(key: &str, ancestor: &str) -> bool {
    key == ancestor || (key.len() > ancestor.len() && key.starts_with(ancestor) && key.as_bytes()[ancestor.len()] == b'\\')
}

/// Search results that no longer exist: of `entries`, those inside one of `scope` (lexical
/// keys of the operation's sources) whose path is gone. Touches the disk.
fn vanished_results(entries: &[Arc<Entry>], scope: &[String]) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|e| {
            let key = lexical_key(&e.path);
            scope.iter().any(|s| key_within(&key, s))
        })
        .filter(|e| e.path.symlink_metadata().is_err())
        .map(|e| e.path.clone())
        .collect()
}

// ---- sidebar / preview / search helpers -------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarKind {
    Home,
    /// A Quick access folder (Desktop, Downloads, …).
    Quick,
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
    /// Index into its collection's folders, for collection folders.
    pub pin: Option<usize>,
    /// The collection a collection item belongs to (0 otherwise).
    pub collection: u64,
    /// A collection item that is a file (`location` holds its path; it's opened, not browsed).
    pub file: bool,
    /// Where it is, shown faintly after the label when another item in its collection has the same name.
    pub hint: Option<String>,
    /// Can be expanded in the tree.
    pub tree: bool,
    pub kind: SidebarKind,
}

/// For items that share a name (ignoring case) with another one: their parent folder's name, or
/// the parent's full path when those match too. `None` for names that are unique.
pub fn name_hints(paths: &[PathBuf]) -> Vec<Option<String>> {
    let key = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_else(|| p.display().to_string().to_lowercase());
    let parent_name = |p: &Path| p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned());
    let parent_path = |p: &Path| p.parent().map(|d| d.display().to_string());
    paths
        .iter()
        .map(|p| {
            let twins: Vec<&PathBuf> = paths.iter().filter(|q| key(q) == key(p)).collect();
            if twins.len() < 2 {
                return None;
            }
            let short = parent_name(p);
            let clash = twins.iter().filter(|q| parent_name(q).map(|s| s.to_lowercase()) == short.as_ref().map(|s| s.to_lowercase())).count() > 1;
            if clash || short.is_none() { parent_path(p) } else { short }
        })
        .collect()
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum PreviewRead {
    Text(preview::TextFlavor),
    Table(char),
    Image,
    Folder,
    /// Decide from the file's first bytes (unknown or ambiguous extensions).
    Sniff,
}

enum PreviewKind {
    Read(PreviewRead),
    /// Opened by its own worker (PDF), not the preview workers.
    Pdf,
    Ready(PreviewContent),
}

struct PreviewJob {
    key: u64,
    entry: Arc<Entry>,
    read: PreviewRead,
    image_bounds: Option<(u32, u32)>,
    /// Decode every source pixel (zoomed past the display-sized texture).
    full: bool,
    cancel: Arc<AtomicBool>,
    trace: preview::Trace,
}

fn start_preview_worker(tx: mpsc::Sender<Msg>) -> async_channel::Sender<Option<PreviewJob>> {
    // A blocked read leaves a second worker free. Only the newest queued job is kept.
    let (sender, jobs) = async_channel::bounded::<Option<PreviewJob>>(1);
    for _ in 0..2 {
        let (jobs, tx) = (jobs.clone(), tx.clone());
        std::thread::spawn(move || {
            crate::win::com_init_thread();
            while let Ok(job) = jobs.recv_blocking() {
                if jobs.is_closed() {
                    break;
                }
                let Some(job) = job else { continue };
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let emit = |content: PreviewContent| {
                    if !job.cancel.load(Ordering::Relaxed) {
                        let _ = tx.send(Msg::Preview { key: job.key, content });
                    }
                };
                let content = read_preview(&job, &emit);
                job.trace.mark("detail ready");
                emit(content);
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

const IMAGE_EXTS: [&str; 10] = ["png", "apng", "jpg", "jpeg", "gif", "bmp", "webp", "ico", "tif", "tiff"];
/// Decoded by Windows Imaging Component codecs when installed (HEIF/AVIF extensions, camera
/// RAW codecs, JPEG XR, DDS); otherwise the shell thumbnail is shown.
const WIC_EXTS: [&str; 19] = [
    "heic", "heif", "avif", "jxr", "wdp", "hdp", "dds", "jfif", "dng", "cr2", "cr3", "nef", "nrw", "arw", "orf", "rw2", "raf", "pef", "srw",
];
const TEXT_EXTS: [&str; 41] = [
    "txt", "md", "markdown", "log", "json", "toml", "yaml", "yml", "xml", "ini", "cfg", "conf", "rs", "py", "js", "tsx", "jsx", "c", "h",
    "cpp", "hpp", "cs", "go", "java", "kt", "rb", "php", "sh", "ps1", "bat", "cmd", "html", "htm", "css", "sql", "lua", "svg", "gitignore",
    "editorconfig", "reg", "srt",
];
/// Largest image decoded for the preview.
pub const PREVIEW_IMAGE_MAX: u64 = 40 * 1024 * 1024;
/// Bytes of delimited text parsed into a table.
const PREVIEW_TABLE_MAX: usize = 4 * 1024 * 1024;
const PREVIEW_OFFLINE: &str = "This file is online-only or offline. Folio doesn't download it just to preview it.";

fn is_raw_ext(ext: &str) -> bool {
    WIC_EXTS[8..].contains(&ext)
}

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
    // `.ts` is TypeScript or MPEG-TS video; the content decides.
    if matches!(ext.as_str(), "ts" | "mts" | "m2ts") {
        return PreviewKind::Read(PreviewRead::Sniff);
    }
    if let Some(kind) = media::Kind::from_extension(&ext) {
        return PreviewKind::Ready(PreviewContent::Media(kind));
    }
    if ext == "pdf" {
        return PreviewKind::Pdf;
    }
    let name_ext = e.name.trim_start_matches('.').to_lowercase();
    if IMAGE_EXTS.contains(&ext.as_str()) || WIC_EXTS.contains(&ext.as_str()) {
        if e.size > PREVIEW_IMAGE_MAX && !is_raw_ext(&ext) {
            return PreviewKind::Ready(PreviewContent::Thumbnail);
        }
        return PreviewKind::Read(PreviewRead::Image);
    }
    match ext.as_str() {
        "csv" => return PreviewKind::Read(PreviewRead::Table(',')),
        "tsv" | "tab" => return PreviewKind::Read(PreviewRead::Table('\t')),
        "md" | "markdown" => return PreviewKind::Read(PreviewRead::Text(preview::TextFlavor::Markdown)),
        _ => {}
    }
    if TEXT_EXTS.contains(&ext.as_str()) || (ext.is_empty() && TEXT_EXTS.contains(&name_ext.as_str())) {
        return PreviewKind::Read(PreviewRead::Text(preview::TextFlavor::Plain));
    }
    // Anything else: look at the content (unknown text, misnamed PDFs and images); binary
    // types fall back to the shell thumbnail.
    PreviewKind::Read(PreviewRead::Sniff)
}

fn read_preview(job: &PreviewJob, emit: &dyn Fn(PreviewContent)) -> PreviewContent {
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
        PreviewRead::Text(flavor) => read_text_doc(path, flavor, &job.cancel, &job.trace, emit),
        PreviewRead::Table(delimiter) => read_table(path, delimiter, &job.cancel),
        PreviewRead::Image => read_image_preview(job, emit),
        PreviewRead::Folder => {
            let mut last = Instant::now();
            let stats = fs::tree_stats_progress(path, &job.cancel, &mut |partial| {
                // Stream running totals (~150 ms) so big folders show progress.
                if last.elapsed() >= Duration::from_millis(150) {
                    last = Instant::now();
                    emit(PreviewContent::Folder { stats: Some(*partial), measuring: true });
                }
            });
            PreviewContent::Folder { stats: Some(stats), measuring: false }
        }
        PreviewRead::Sniff => {
            let head = match read_preview_bytes(path, preview::SNIFF_BYTES, &job.cancel) {
                Ok(head) => head,
                Err(e) => return PreviewContent::Message(format!("Can't read this file: {e}")),
            };
            job.trace.mark("sniffed");
            match preview::sniff(&head) {
                preview::Sniffed::MpegTs => PreviewContent::Media(media::Kind::Video),
                preview::Sniffed::Image => read_image_preview(job, emit),
                // Opened by the PDF worker once the UI sees this.
                preview::Sniffed::Pdf => PreviewContent::PdfFound,
                preview::Sniffed::Text(_) => read_text_doc(path, preview::TextFlavor::Plain, &job.cancel, &job.trace, emit),
                preview::Sniffed::Binary => {
                    let ext = Path::new(&job.entry.name).extension();
                    if ext.is_none() || ext.is_some_and(|x| matches!(x.to_string_lossy().to_lowercase().as_str(), "bin" | "dat" | "dmp" | "raw")) {
                        match read_preview_bytes(path, preview::HEX_MAX + 1, &job.cancel) {
                            Ok(mut bytes) => {
                                let truncated = bytes.len() > preview::HEX_MAX;
                                bytes.truncate(preview::HEX_MAX);
                                PreviewContent::Hex { bytes: bytes.into(), truncated }
                            }
                            Err(e) => PreviewContent::Message(format!("Can't read this file: {e}")),
                        }
                    } else {
                        PreviewContent::Thumbnail
                    }
                }
            }
        }
    }
}

fn check_preview_cancelled(cancel: &AtomicBool) -> std::io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Preview cancelled"))
    } else {
        Ok(())
    }
}

/// Appends up to `limit` total bytes from `file` to `bytes`, in cancellable chunks.
fn read_more(file: &mut std::fs::File, bytes: &mut Vec<u8>, limit: usize, cancel: &AtomicBool) -> std::io::Result<bool> {
    use std::io::Read;
    let mut chunk = vec![0; 64 * 1024];
    while bytes.len() < limit {
        check_preview_cancelled(cancel)?;
        let remaining = (limit - bytes.len()).min(chunk.len());
        let read = file.read(&mut chunk[..remaining])?;
        if read == 0 {
            return Ok(true);
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    check_preview_cancelled(cancel)?;
    Ok(false)
}

fn read_preview_bytes(path: &Path, limit: usize, cancel: &AtomicBool) -> std::io::Result<Vec<u8>> {
    check_preview_cancelled(cancel)?;
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    read_more(&mut file, &mut bytes, limit, cancel)?;
    Ok(bytes)
}

/// Text in two steps: the first [`preview::TEXT_FIRST_CHUNK`] at once, then up to
/// [`preview::TEXT_VIEW_MAX`]. Lines are indexed for virtual rendering.
fn read_text_doc(path: &Path, flavor: preview::TextFlavor, cancel: &AtomicBool, trace: &preview::Trace, emit: &dyn Fn(PreviewContent)) -> PreviewContent {
    let fail = |e: std::io::Error| PreviewContent::Message(format!("Can't read this file: {e}"));
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) => return fail(e),
    };
    let mut bytes = Vec::new();
    let ended = match read_more(&mut file, &mut bytes, preview::TEXT_FIRST_CHUNK, cancel) {
        Ok(ended) => ended,
        Err(e) => return fail(e),
    };
    let Some(encoding) = preview::detect_encoding(&bytes[..bytes.len().min(preview::SNIFF_BYTES)]) else {
        return PreviewContent::Message("This looks like a binary file; there's no text preview.".into());
    };
    let doc = |bytes: &[u8], truncated: bool, loading_more: bool| {
        let mut bytes = bytes.to_vec();
        if truncated {
            preview::trim_partial(&mut bytes, encoding);
        }
        let flavor = if flavor == preview::TextFlavor::Markdown && bytes.len() > MARKDOWN_MAX { preview::TextFlavor::Plain } else { flavor };
        PreviewContent::Text(Arc::new(preview::TextDoc::new(preview::decode(&bytes, encoding), encoding, truncated, loading_more, flavor)))
    };
    if ended {
        return doc(&bytes, false, false);
    }
    emit(doc(&bytes, true, true));
    trace.mark("first text chunk");
    let ended = match read_more(&mut file, &mut bytes, preview::TEXT_VIEW_MAX, cancel) {
        Ok(ended) => ended,
        Err(e) => return fail(e),
    };
    doc(&bytes, !ended, false)
}

/// Markdown larger than this is shown as plain text (rendering is not virtualized).
const MARKDOWN_MAX: usize = 512 * 1024;

fn read_table(path: &Path, delimiter: char, cancel: &AtomicBool) -> PreviewContent {
    let mut bytes = match read_preview_bytes(path, PREVIEW_TABLE_MAX + 1, cancel) {
        Ok(bytes) => bytes,
        Err(e) => return PreviewContent::Message(format!("Can't read this file: {e}")),
    };
    let truncated = bytes.len() > PREVIEW_TABLE_MAX;
    bytes.truncate(PREVIEW_TABLE_MAX);
    let Some(encoding) = preview::detect_encoding(&bytes[..bytes.len().min(preview::SNIFF_BYTES)]) else {
        return PreviewContent::Message("This looks like a binary file; there's no text preview.".into());
    };
    if truncated {
        preview::trim_partial(&mut bytes, encoding);
    }
    let table = preview::parse_table(&preview::decode(&bytes, encoding), delimiter, truncated);
    PreviewContent::Table(Arc::new(table))
}

/// Reads only the header: source size after EXIF orientation.
fn image_header_dimensions(path: &Path) -> Option<(u32, u32)> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    let turned = matches!(decoder.orientation().ok()?, image::metadata::Orientation::Rotate90 | image::metadata::Orientation::Rotate270
        | image::metadata::Orientation::Rotate90FlipH | image::metadata::Orientation::Rotate270FlipH);
    Some(if turned { (h, w) } else { (w, h) })
}

fn read_image_preview(job: &PreviewJob, emit: &dyn Fn(PreviewContent)) -> PreviewContent {
    let path = &job.entry.path;
    let ext = Path::new(&job.entry.name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    let bounds = if job.full { None } else { job.image_bounds };
    // Header first: Peek takes its final size before the pixels are decoded.
    if !job.full {
        if let Some(dimensions) = image_header_dimensions(path) {
            job.trace.mark("header dimensions");
            emit(PreviewContent::ImagePending { dimensions: Some(dimensions) });
        }
    }
    let decoded = if WIC_EXTS.contains(&ext.as_str()) {
        None
    } else {
        match read_preview_bytes(path, PREVIEW_IMAGE_MAX as usize + 1, &job.cancel) {
            Ok(bytes) if bytes.len() as u64 > PREVIEW_IMAGE_MAX => return PreviewContent::Thumbnail,
            Ok(bytes) => match decode_preview_image(&bytes, bounds, &job.cancel) {
                Ok(decoded) => Some(decoded),
                Err(image::ImageError::Limits(_)) if !job.full => return PreviewContent::Message("This image is too large to preview.".into()),
                Err(image::ImageError::IoError(e)) if e.kind() == std::io::ErrorKind::Interrupted => return PreviewContent::Loading,
                // Unknown to the image crate: an installed Windows codec may know it.
                Err(_) => None,
            },
            Err(e) => return PreviewContent::Message(format!("Can't read this file: {e}")),
        }
    };
    let decoded = match decoded {
        Some(decoded) => decoded,
        None => {
            // Camera RAW: the embedded preview first, then (after a short pause, if the user is
            // still here and the file unchanged) the full decode.
            if is_raw_ext(&ext) && !job.full {
                if let Some(quick) = wic::decode(path, bounds, true, &job.cancel) {
                    let stamp = file_stamp(path);
                    job.trace.mark("raw embedded preview");
                    emit(quick.into_content());
                    std::thread::sleep(Duration::from_millis(60));
                    if job.cancel.load(Ordering::Relaxed) || file_stamp(path) != stamp {
                        return PreviewContent::Loading;
                    }
                }
            }
            match wic::decode(path, bounds, false, &job.cancel) {
                Some(decoded) => decoded,
                None if job.cancel.load(Ordering::Relaxed) => return PreviewContent::Loading,
                None => return PreviewContent::Thumbnail,
            }
        }
    };
    decoded.into_content()
}

fn file_stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

/// A decoded preview image (BGRA, display-sized unless `full`).
pub struct DecodedImage {
    pub image: RenderImage,
    pub dimensions: (u32, u32),
    pub alpha: bool,
    pub full: bool,
    pub info: Vec<(String, String)>,
}

impl DecodedImage {
    fn into_content(self) -> PreviewContent {
        PreviewContent::Image { image: Arc::new(self.image), dimensions: self.dimensions, alpha: self.alpha, full: self.full, info: Arc::new(self.info) }
    }
}

fn decode_preview_image(bytes: &[u8], bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> image::ImageResult<DecodedImage> {
    use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
    use image::{AnimationDecoder, ImageDecoder, ImageFormat, ImageReader};
    use std::io::Cursor;

    check_preview_cancelled(cancel)?;
    let format = image::guess_format(bytes)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(if bounds.is_none() { 256 } else { 64 } * 1024 * 1024);

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    let mut dimensions = decoder.dimensions();
    let exif = decoder.exif_metadata().ok().flatten();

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
        ImageFormat::Png => {
            let mut png = PngDecoder::new(Cursor::new(bytes))?;
            png.set_limits(limits)?;
            if png.is_apng()? { preview_frames(png.apng()?.into_frames(), bounds, cancel)? } else { Vec::new() }
        }
        _ => Vec::new(),
    };
    let animated = frames.len() > 1;
    if frames.is_empty() {
        check_preview_cancelled(cancel)?;
        let orientation = decoder.orientation()?;
        let mut image = image::DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        dimensions = (image.width(), image.height());
        let buffer = resize_preview_frame(image.into_rgba8(), bounds, cancel)?;
        frames.push(image::Frame::new(buffer));
    }
    let full = frames.first().is_some_and(|f| f.buffer().dimensions() == dimensions);
    let mut alpha = false;
    for frame in &mut frames {
        // GPUI uploads render frames in BGRA order.
        for chunk in frame.buffer_mut().chunks_mut(64 * 1024) {
            check_preview_cancelled(cancel)?;
            for pixel in chunk.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                alpha |= pixel[3] != 255;
            }
        }
    }
    let mut info = vec![("Format".to_string(), format!("{format:?}").to_uppercase()), ("Dimensions".into(), format!("{} × {} px", dimensions.0, dimensions.1))];
    if animated {
        info.push(("Frames".into(), frames.len().to_string()));
    }
    if let Some(exif) = exif {
        info.extend(preview::exif_summary(&exif));
    }
    Ok(DecodedImage { image: RenderImage::new(frames), dimensions, alpha, full, info })
}

fn resize_preview_frame(buffer: image::RgbaImage, bounds: Option<(u32, u32)>, cancel: &AtomicBool) -> image::ImageResult<image::RgbaImage> {
    check_preview_cancelled(cancel)?;
    let Some((max_width, max_height)) = bounds else { return Ok(buffer) };
    let (width, height) = buffer.dimensions();
    // Up to twice the screen the GPU scales it (like DirectLook): no CPU pass, and zooming in
    // already has every pixel.
    if width <= max_width.saturating_mul(2) && height <= max_height.saturating_mul(2) {
        return Ok(buffer);
    }
    // Larger: a fast area average down to the screen size (a filtered resize of a big photo
    // took as long as decoding it).
    let scale = (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    let width = (f64::from(width) * scale).round().max(1.) as u32;
    let height = (f64::from(height) * scale).round().max(1.) as u32;
    Ok(image::imageops::thumbnail(&buffer, width, height))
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

/// A list entry for an item in the Recycle Bin: its original name and folder, date deleted.
/// A folder chosen in Settings with Windows' folder picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderSetting {
    Startup,
    NewTab,
    Exclude,
}

/// Playback-bar delays offered in Settings (0 = never hide).

/// Quickdraw shortcuts offered in Settings; anything else can be typed into settings.json.
pub const HOTKEY_PRESETS: [&str; 4] = ["Alt+Space", "Ctrl+Alt+Space", "Ctrl+Shift+Space", "Alt+`"];

/// The configured shortcut isn't one of the presets (set by hand in settings.json).
pub fn hotkey_is_custom(p: &Prefs) -> bool {
    let current = crate::hotkey::Hotkey::parse(&p.hotkey).ok();
    !HOTKEY_PRESETS.iter().any(|x| current.is_some() && current == crate::hotkey::Hotkey::parse(x).ok())
}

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

    fn result(source: &str, outcome: Outcome) -> ops::ItemResult {
        ops::ItemResult { source: PathBuf::from(source), target: None, outcome, source_is_dir: false, holders: Vec::new() }
    }

    #[test]
    fn op_card_text() {
        let home = PathBuf::from(r"C:\Users\me");
        let srcs: Vec<PathBuf> = [r"D:\CORE ASSETS\a.mp4", r"D:\CORE ASSETS\b.mp4"].iter().map(PathBuf::from).collect();
        assert_eq!(short_dir(Path::new(r"C:\Users\me\Desktop\sample"), Some(&home)), r"Desktop\sample");
        assert_eq!(short_dir(Path::new(r"D:\CORE ASSETS"), Some(&home)), r"D:\CORE ASSETS");
        assert_eq!(short_dir(&home, Some(&home)), r"C:\Users\me");
        assert_eq!(op_title(Kind::Recycle, &srcs), "Recycling 2 items");
        assert_eq!(op_title(Kind::Copy, &srcs[..1]), "Copying \u{201c}a.mp4\u{201d}");
        assert_eq!(op_context(Kind::Recycle, &srcs, None, Some(&home)), r"From D:\CORE ASSETS");
        assert_eq!(op_context(Kind::Copy, &srcs, Some(Path::new(r"C:\Users\me\Desktop\sample")), Some(&home)), r"To Desktop\sample");
    }

    #[test]
    fn finished_cards() {
        let srcs: Vec<PathBuf> = [r"D:\x\a", r"D:\x\b", r"D:\x\c"].iter().map(PathBuf::from).collect();
        let dest = PathBuf::from(r"E:\out");
        let key = || ("t".to_string(), "w".to_string());
        let mut s = ops::Status::default();
        s.results = vec![result(r"D:\x\a", Outcome::Done), result(r"D:\x\b", Outcome::Done), result(r"D:\x\c", Outcome::Skipped("exists".into()))];
        let card = finished_card(1, Kind::Copy, &srcs, Some(&dest), None, &s, key(), Some(3), None);
        assert_eq!(card.state, CardState::Done);
        assert_eq!(card.title, "Copied 2 items");
        assert_eq!(card.context, "To E:\\out");
        assert_eq!(card.note, "2 of 3 copied \u{b7} 1 skipped");
        assert_eq!(card.left, Some(CARD_DONE_TTL));

        s.results[2] = result(r"D:\x\c", Outcome::Failed("Access is denied".into()));
        let card = finished_card(2, Kind::Copy, &srcs, Some(&dest), None, &s, key(), None, None);
        assert_eq!(card.state, CardState::Problem { expanded: false });
        assert_eq!(card.title, "1 item couldn\u{2019}t be copied");
        assert_eq!(card.problems, vec![("c".to_string(), "Access is denied".to_string())]);
        assert_eq!(card.retryable, 1);
        assert_eq!(card.left, None, "failures stay until dismissed");

        s.results[2] = result(r"D:\x\c", Outcome::Cancelled);
        let card = finished_card(3, Kind::Recycle, &srcs, None, None, &s, key(), None, None);
        assert_eq!(card.state, CardState::Cancelled);
        assert_eq!(card.title, "Recycle cancelled");
        assert_eq!(card.note, "2 of 3 items completed before cancel");
    }

    #[test]
    fn same_named_items_get_where_they_are() {
        let paths: Vec<PathBuf> = [r"D:\folio\src", r"D:\notes\src", r"D:\readme.md", r"E:\a\x\SRC", r"F:\a\x\src"].iter().map(PathBuf::from).collect();
        let hints = name_hints(&paths);
        assert_eq!(hints[0].as_deref(), Some("folio"));
        assert_eq!(hints[1].as_deref(), Some("notes"));
        assert_eq!(hints[2], None, "unique names get no hint");
        // Same name and same parent name: the parent's full path.
        assert_eq!(hints[3].as_deref(), Some(r"E:\a\x"));
        assert_eq!(hints[4].as_deref(), Some(r"F:\a\x"));
    }

    #[test]
    fn scrubbing_throttles_seeks_but_always_sends_the_release() {
        let start = Instant::now();
        assert!(!scrub_due(start, start + Duration::from_millis(40), false), "too soon");
        assert!(scrub_due(start, start + PEEK_SCRUB_INTERVAL, false));
        assert!(scrub_due(start, start, true), "release is never dropped");
    }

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
        let wanted = Columns { name: 360., folder: None, date: Some(170.), kind: Some(140.), size: Some(110.), checkbox: false };
        assert_eq!(Columns::fit(wanted, 1400.), wanted, "wide windows keep the chosen widths");
        assert!(Columns::fit(wanted, 700.).name < 360., "Name gives way in a narrow window");
        assert!(Columns::fit(wanted, 560.).name >= NAME_MIN);
        let mid = Columns::fit(wanted, 560.);
        let used: f32 = [mid.date, mid.kind, mid.size].iter().flatten().sum();
        assert!(used <= 560. - NAME_MIN, "Name keeps its minimum: {mid:?}");
        let narrow = Columns::fit(wanted, 330.);
        assert!(narrow.kind.is_none(), "least important column hides first: {narrow:?}");
        assert!(narrow.size.is_some());
    }

    #[test]
    fn text_preview_streams_large_files_and_rejects_binary() {
        let t = fs::tests::TempDir::new("preview");
        let cancel = AtomicBool::new(false);
        let trace = preview::Trace::new("test");
        let read = |name: &str| {
            let first = std::cell::RefCell::new(None);
            let last = read_text_doc(&t.0.join(name), preview::TextFlavor::Plain, &cancel, &trace, &|c| {
                first.borrow_mut().get_or_insert(c);
            });
            (first.into_inner(), last)
        };
        // Beyond the first chunk: a partial document first, then the whole file.
        std::fs::write(t.0.join("a.txt"), "x\n".repeat(200_000)).unwrap();
        match read("a.txt") {
            (Some(PreviewContent::Text(first)), PreviewContent::Text(full)) => {
                assert!(first.loading_more && first.line_count() < full.line_count());
                assert_eq!(full.line_count(), 200_000);
                assert!(!full.truncated && !full.loading_more);
            }
            other => panic!("{other:?}"),
        }
        std::fs::write(t.0.join("b.bin"), [0u8, 1, 2, 0, 5]).unwrap();
        assert!(matches!(read("b.bin").1, PreviewContent::Message(_)));
        std::fs::write(t.0.join("utf16.txt"), [0xff, 0xfe, b'A', 0, b'B', 0]).unwrap();
        assert!(matches!(read("utf16.txt").1, PreviewContent::Text(doc) if doc.line(0) == "AB"));
        let subs = list_subfolders(&t.0, fs::Visibility::default()).unwrap();
        assert!(subs.is_empty());
    }

    #[test]
    fn preview_kind_sniffs_ambiguous_and_unknown_files() {
        let entry = |name: &str| Entry {
            name: name.into(),
            path: PathBuf::from(r"C:\x").join(name),
            is_dir: false,
            size: 10,
            modified: None,
            kind: String::new(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: None,
        };
        assert!(matches!(preview_kind(&entry("app.ts")), PreviewKind::Read(PreviewRead::Sniff)), ".ts may be video");
        assert!(matches!(preview_kind(&entry("data.csv")), PreviewKind::Read(PreviewRead::Table(','))));
        assert!(matches!(preview_kind(&entry("README.md")), PreviewKind::Read(PreviewRead::Text(preview::TextFlavor::Markdown))));
        assert!(matches!(preview_kind(&entry("doc.pdf")), PreviewKind::Pdf));
        assert!(matches!(preview_kind(&entry("photo.heic")), PreviewKind::Read(PreviewRead::Image)));
        assert!(matches!(preview_kind(&entry("noext")), PreviewKind::Read(PreviewRead::Sniff)));
    }

    #[test]
    fn folder_stats_stream_progress() {
        let t = fs::tests::TempDir::new("stats");
        for i in 0..3 {
            let d = t.0.join(format!("d{i}"));
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("f"), "12345").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut updates = Vec::new();
        let stats = fs::tree_stats_progress(&t.0, &cancel, &mut |s| updates.push(*s));
        assert_eq!((stats.files, stats.dirs, stats.bytes), (3, 3, 15));
        assert_eq!(updates.len(), 4, "one update per folder read");
        assert!(updates.windows(2).all(|w| w[0].files <= w[1].files));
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
        // Up to twice the bounds the GPU scales it; beyond that it's shrunk to the bounds.
        let decoded = decode_preview_image(&encode(4), Some((2, 2)), &cancel).unwrap();
        assert_eq!(decoded.dimensions, (4, 1));
        assert_eq!(i32::from(decoded.image.size(0).width), 4);
        assert!(decoded.full && !decoded.alpha);
        let decoded = decode_preview_image(&encode(5), Some((2, 2)), &cancel).unwrap();
        assert_eq!(decoded.dimensions, (5, 1));
        assert_eq!(i32::from(decoded.image.size(0).width), 2);
        assert!(!decoded.full && !decoded.alpha);
        let decoded = decode_preview_image(&encode(1), None, &cancel).unwrap();
        assert_eq!(decoded.image.as_bytes(0), Some(&[128, 0, 255, 255][..]));
        assert!(decoded.full);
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

    fn record(title: &str, when: &str) -> HistoryRecord {
        HistoryRecord { title: title.into(), when: when.into(), kind: Kind::Copy, dest: None, results: Vec::new(), details: Vec::new() }
    }

    fn test_entry(path: &Path, is_dir: bool, size: u64) -> Arc<Entry> {
        Arc::new(Entry {
            name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            path: path.to_path_buf(),
            is_dir,
            size,
            modified: None,
            kind: String::new(),
            hidden: false,
            system: false,
            attrs: 0,
            original: None,
            folder: None,
            drive: None,
        })
    }

    #[test]
    fn lexical_keys_compare_paths_without_the_disk() {
        assert_eq!(lexical_key(Path::new(r"C:\Users\Me\")), r"c:\users\me");
        assert_eq!(lexical_key(Path::new("C:/Users/./Me/../Me")), r"c:\users\me");
        assert_eq!(lexical_key(Path::new(r"\\?\C:\Data")), r"c:\data");
        assert_eq!(lexical_key(Path::new(r"\\?\UNC\server\share\x")), r"\\server\share\x");
        assert_eq!(lexical_key(Path::new(r"C:\")), "c:");
        let k = |p: &str| lexical_key(Path::new(p));
        assert!(key_within(&k(r"C:\foo\bar"), &k(r"C:\foo")));
        assert!(key_within(&k(r"C:\foo"), &k(r"c:\FOO\")));
        assert!(!key_within(&k(r"C:\foobar"), &k(r"C:\foo")), "a longer sibling name isn't inside");
        assert!(key_within(&k(r"C:\foo"), &k(r"C:\")), "everything on a drive is inside its root");
        assert!(!key_within(&k(r"D:\foo"), &k(r"C:\")));
        assert!(key_within(&k(r"\\server\share\a"), &k(r"\\server\share")));
    }

    #[test]
    fn history_merge_keeps_newer_first_without_duplicates() {
        let mine = vec![record("b", "2"), record("a", "1")];
        let saved = vec![record("c", "3"), record("a", "1"), record("z", "0")];
        let merged = merge_history(&mine, saved);
        let titles: Vec<&str> = merged.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["b", "a", "c", "z"]);
        let many: Vec<HistoryRecord> = (0..60).map(|i| record("x", &i.to_string())).collect();
        assert_eq!(merge_history(&many, vec![record("y", "y")]).len(), HISTORY_LIMIT);
        // Folding two windows' saves keeps both windows' new records.
        let disk = merge_history(&[record("from a", "5")], vec![record("old", "1")]);
        let disk = merge_history(&[record("from b", "6"), record("old", "1")], disk);
        let titles: Vec<&str> = disk.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["from b", "old", "from a"]);
    }

    #[test]
    fn drive_changes_ignore_free_space_for_folder_checks() {
        let drive = |root: &str, connected: bool, free: u64| DriveInfo {
            root: PathBuf::from(root),
            label: String::new(),
            kind: fs::DriveKind::Fixed,
            total: Some(100),
            free: Some(free),
            remote: None,
            connected,
        };
        let old = vec![drive(r"C:\", true, 10), drive(r"Z:\", true, 5)];
        assert_eq!(drives_changed(&old, &[drive(r"C:\", true, 10), drive(r"Z:\", true, 5)]), (false, false));
        assert_eq!(drives_changed(&old, &[drive(r"C:\", true, 9), drive(r"Z:\", true, 5)]), (false, true));
        assert_eq!(drives_changed(&old, &[drive(r"C:\", true, 10), drive(r"Z:\", false, 5)]), (true, true));
        assert_eq!(drives_changed(&old, &[drive(r"C:\", true, 10)]), (true, true));
    }

    #[test]
    fn drop_kind_uses_the_drag_description() {
        let sources = DragSources::new(&[PathBuf::from(r"C:\a\folder"), PathBuf::from(r"C:\a\file.txt")], |p| p.extension().is_none());
        let kind = |dest: &str, external, ctrl, shift| Explorer::drop_kind_for(&sources, Path::new(dest), external, ctrl, shift);
        assert_eq!(kind(r"C:\a\folder", false, false, false), Err("Can't put a folder inside itself".into()));
        assert_eq!(kind(r"c:\A\Folder\sub", false, false, false), Err("Can't put a folder inside itself".into()));
        assert_eq!(kind(r"C:\a", false, false, false), Err("Already in this folder".into()));
        assert_eq!(kind(r"C:\a", false, true, false), Ok(Kind::Copy), "Ctrl copies into the same folder");
        assert_eq!(kind(r"C:\b", false, false, false), Ok(Kind::Move), "same drive moves");
        assert_eq!(kind(r"D:\b", false, false, false), Ok(Kind::Copy), "another drive copies");
        assert_eq!(kind(r"D:\b", false, false, true), Ok(Kind::Move), "Shift moves");
        assert_eq!(kind(r"C:\b", true, false, false), Ok(Kind::Copy), "drops from other apps copy");
        assert_eq!(kind(r"C:\a\folderx", false, false, false), Ok(Kind::Move), "a sibling isn't inside");
        let none = DragSources::new(&[], |_| false);
        assert!(Explorer::drop_kind_for(&none, Path::new(r"C:\"), false, false, false).is_err());
        assert_ne!(sources.id, none.id, "each drag is told apart");
    }

    #[test]
    fn vanished_results_are_limited_to_the_operation() {
        let t = fs::tests::TempDir::new("vanished");
        let kept = t.0.join("kept.txt");
        std::fs::write(&kept, "x").unwrap();
        let moved = t.0.join("moved");
        let outside = PathBuf::from(r"Q:\no\such\file.txt");
        let entries = vec![test_entry(&kept, false, 1), test_entry(&moved.join("inner.txt"), false, 1), test_entry(&outside, false, 1)];
        let scope = vec![lexical_key(&moved), lexical_key(&kept)];
        // `outside` is gone too, but the operation didn't touch it.
        assert_eq!(vanished_results(&entries, &scope), vec![moved.join("inner.txt")]);
    }

    #[test]
    fn selection_summary_text() {
        let e = |p: &str, dir, size| test_entry(Path::new(p), dir, size);
        assert_eq!(summarize_selection(&[]), None);
        assert_eq!(summarize_selection(&[e(r"C:\a.txt", false, 2048)]).unwrap(), format!("1 file selected, {}", fs::format_size(2048)));
        assert_eq!(summarize_selection(&[e(r"C:\d", true, 0), e(r"C:\e", true, 0)]).unwrap(), "2 folders selected (open Properties for size)");
        assert!(summarize_selection(&[e(r"C:\d", true, 0), e(r"C:\a", false, 1), e(r"C:\b", false, 1)]).unwrap().starts_with("2 files and 1 folder selected"));
    }

    #[test]
    fn arrivals_are_selected_only_in_the_receiving_tab() {
        let dir = |id, p: &str| Tab::new(id, Location::Dir(PathBuf::from(p)));
        // Two tabs (e.g. two panes) on the destination; the paste/drop came from the second.
        let mut tabs = vec![dir(1, r"D:\Dest"), dir(2, r"d:\dest\"), dir(3, r"D:\Other")];
        let key = lexical_key(Path::new(r"D:\Dest"));
        assert_eq!(arrival_tab(&tabs, Some(2), &key), Some(1), "the receiver, not the first tab on the folder");
        assert_eq!(arrival_tab(&tabs, Some(3), &key), None, "receiver isn't on the destination");
        assert_eq!(arrival_tab(&tabs, None, &key), None);
        // The receiver navigated away (or was closed) before the operation finished.
        tabs[1].location = Location::Dir(PathBuf::from(r"D:\Elsewhere"));
        assert_eq!(arrival_tab(&tabs, Some(2), &key), None);
        tabs.remove(1);
        assert_eq!(arrival_tab(&tabs, Some(2), &key), None);
        tabs.push(Tab::new(4, Location::RecycleBin));
        assert_eq!(arrival_tab(&tabs, Some(4), &key), None, "not a folder");
    }

    #[test]
    fn clicks_resolve_the_item_drawn_in_the_tab_drawn() {
        let mut t = Tab::new(7, Location::Dir(PathBuf::from(r"C:\x")));
        let (a, b, c) = (PathBuf::from(r"C:\x\a"), PathBuf::from(r"C:\x\b"), PathBuf::from(r"C:\x\c"));
        t.entries = [&a, &b, &c].iter().map(|p| test_entry(p, false, 1)).collect();
        assert_eq!(t.resolve_item(7, 1, &b), Some(1));
        assert_eq!(t.resolve_item(8, 1, &b), None, "a row drawn for another pane's tab");
        // A refresh reordered the list between drawing and the click: follow the item.
        t.entries.reverse();
        assert_eq!(t.resolve_item(7, 0, &a), Some(2));
        // The item went away: nothing, rather than whatever now sits at that index.
        t.entries.retain(|e| e.path != b);
        assert_eq!(t.resolve_item(7, 1, &b), None);
    }

    #[test]
    fn modifier_changes_redo_the_drop_hint_and_the_drop_follows_it() {
        let sources = Rc::new(DragSources::new(&[PathBuf::from(r"C:\a\file.txt")], |_| false));
        let hover = HoverDrop { sources: sources.clone(), dest: PathBuf::from(r"C:\b"), position: Point::default(), external: false };
        let mut cache = None;
        let hint = drop_hint_for(&hover, false, false, &mut cache);
        assert_eq!((hint.text.as_str(), hint.ok), ("Move to b", true), "same drive moves");
        assert_eq!(shown_drop(cache.clone(), &hover.dest, sources.id), Some(Ok(Kind::Move)));
        // Ctrl pressed with the pointer still: the label and the cached result both change.
        let hint = drop_hint_for(&hover, true, false, &mut cache);
        assert_eq!(hint.text, "Copy to b");
        assert_eq!(shown_drop(cache.clone(), &hover.dest, sources.id), Some(Ok(Kind::Copy)));
        // Released again: back to a move.
        let hint = drop_hint_for(&hover, false, false, &mut cache);
        assert_eq!(hint.text, "Move to b");
        assert_eq!(shown_drop(cache.clone(), &hover.dest, sources.id), Some(Ok(Kind::Move)));
        // Another app's items always copy, whatever the keys.
        let ext = HoverDrop { external: true, ..hover.clone() };
        assert_eq!(drop_hint_for(&ext, false, true, &mut cache).text, "Copy to b");
        assert_eq!(shown_drop(cache.clone(), &ext.dest, sources.id), Some(Ok(Kind::Copy)));
        // The cached result is used only for the same target and drag.
        assert_eq!(shown_drop(cache.clone(), Path::new(r"C:\c"), sources.id), None);
        assert_eq!(shown_drop(cache, &hover.dest, sources.id + 1), None);
    }
}
