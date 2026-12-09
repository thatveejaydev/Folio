//! Quickdraw, the search palette: a borderless, always-on-top window opened by the global hotkey that
//! finds files, folders and apps. The window is created once and then only shown and hidden,
//! so it appears instantly; the index and app list live in [`Engine`] for the whole session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::apps;
use crate::fs::Location;
use crate::icons::{self, Icons, Source};
use crate::index::{self, IndexService, Phase};
use crate::prefs::{Prefs, RecentLaunch};
use crate::search::{self, Hit, HitKind, Results, Searcher};
use crate::shell::{self, ImageMode};
use crate::win;

const CONTEXT: &str = "Palette";
pub const WIDTH: f32 = 680.;
const INPUT_HEIGHT: f32 = 56.;
const STATUS_HEIGHT: f32 = 28.;
const ROW_HEIGHT: f32 = 48.;
const HEADER_HEIGHT: f32 = 26.;
const MAX_LIST_HEIGHT: f32 = 432.;
const ICON_SIZE: f32 = 28.;

actions!(
    palette,
    [
        PaletteClose, PaletteNext, PalettePrev, PalettePageDown, PalettePageUp, PaletteOpen, PaletteOpenLocation,
        PaletteRunAsAdmin, PaletteOpenWith, PaletteProperties, PaletteCopyPath, PaletteContextMenu
    ]
);

pub fn bind_keys(cx: &mut App) {
    let p = Some(CONTEXT);
    let i = Some("Palette > Input");
    cx.bind_keys([
        KeyBinding::new("escape", PaletteClose, p),
        KeyBinding::new("down", PaletteNext, i),
        KeyBinding::new("up", PalettePrev, i),
        KeyBinding::new("tab", PaletteNext, i),
        KeyBinding::new("shift-tab", PalettePrev, i),
        KeyBinding::new("pagedown", PalettePageDown, i),
        KeyBinding::new("pageup", PalettePageUp, i),
        KeyBinding::new("enter", PaletteOpen, i),
        KeyBinding::new("ctrl-enter", PaletteOpenLocation, i),
        KeyBinding::new("ctrl-shift-enter", PaletteRunAsAdmin, i),
        KeyBinding::new("shift-enter", PaletteOpenWith, i),
        KeyBinding::new("alt-enter", PaletteProperties, i),
        KeyBinding::new("ctrl-shift-c", PaletteCopyPath, i),
        KeyBinding::new("shift-f10", PaletteContextMenu, i),
    ]);
}

fn debug(msg: impl FnOnce() -> String) {
    if std::env::var_os("FOLIO_DEBUG").is_some() {
        eprintln!("palette: {}", msg());
    }
}

// ---- the engine: index, apps and the search thread ---------------------------------------

struct Engine {
    index: IndexService,
    apps: Arc<Mutex<Vec<apps::App>>>,
    apps_refreshed: Option<Instant>,
    searcher: Searcher,
    /// Windows' Recent items as usage keys → last opened, and when they were last read.
    recent: Arc<HashMap<String, u64>>,
    recent_refreshed: Option<Instant>,
}

/// Recent items read at most (newest first).
const MAX_RECENT_ITEMS: usize = 500;

/// The palette window and its engine.
#[derive(Default)]
struct Launcher {
    window: Option<(AnyWindowHandle, Entity<Palette>, isize)>,
    visible: bool,
    engine: Option<Engine>,
    /// Bumped on every hide, so an idle trim only runs if the palette stayed hidden.
    hidden_seq: u64,
    /// Bumped on every settings change that needs a restart, so a burst of them restarts once.
    restart_seq: u64,
    /// The Open / Save dialog that was in front when Quickdraw opened: Enter on a file or
    /// folder sends it there instead of opening it.
    dialog: Option<isize>,
}

/// How long indexing waits after a drive / exclusion change before restarting, so several
/// changes in a row cost one rescan.
const RESTART_DELAY: Duration = Duration::from_millis(1500);

/// How long Quickdraw stays hidden before its cached icons are released.
const IDLE_TRIM: Duration = Duration::from_secs(30);

impl Global for Launcher {}

fn launcher(cx: &mut App) -> &mut Launcher {
    if !cx.has_global::<Launcher>() {
        cx.set_global(Launcher::default());
    }
    cx.global_mut::<Launcher>()
}

/// Runs `f` on the palette, if its window exists.
fn with_palette(cx: &mut App, f: impl FnOnce(&mut Palette, &mut Window, &mut Context<Palette>)) {
    let Some((handle, palette, _)) = cx.try_global::<Launcher>().and_then(|l| l.window.clone()) else { return };
    let _ = handle.update(cx, |_, window, cx| palette.update(cx, |p, cx| f(p, window, cx)));
}

/// Starts indexing and the search thread (background mode on).
pub fn start(cx: &mut App) {
    start_engine(cx, false);
}

fn start_engine(cx: &mut App, rescan: bool) {
    if launcher(cx).engine.is_some() {
        return;
    }
    let (results_tx, results_rx) = async_channel::unbounded::<Results>();
    let (changed_tx, changed_rx) = async_channel::bounded::<()>(1);
    let prefs = cx.global::<Prefs>().clone();
    let scope = move || {
        let scope = index::Scope::from_prefs(&prefs);
        debug(|| format!("indexing {:?}", scope.roots));
        scope
    };
    let service = IndexService::start(scope, index::index_path(), rescan, move || {
        let _ = changed_tx.try_send(());
    });
    let apps_list = Arc::new(Mutex::new(Vec::new()));
    let searcher = Searcher::new(service.index.clone(), apps_list.clone(), move |r| {
        let _ = results_tx.send_blocking(r);
    });
    launcher(cx).engine = Some(Engine {
        index: service,
        apps: apps_list,
        apps_refreshed: None,
        searcher,
        recent: Arc::default(),
        recent_refreshed: None,
    });
    refresh_apps(cx);
    refresh_recent(cx);
    cx.spawn(async move |cx| {
        while let Ok(r) = results_rx.recv().await {
            cx.update(|cx| with_palette(cx, |p, _, cx| p.on_results(r, cx)));
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        while changed_rx.recv().await.is_ok() {
            cx.update(|cx| with_palette(cx, |p, _, cx| p.on_index_changed(cx)));
            // At most a few updates a second while a scan streams in.
            cx.background_executor().timer(Duration::from_millis(400)).await;
        }
    })
    .detach();
}

/// Stops indexing (background mode off, or before restarting with a new scope).
pub fn stop(cx: &mut App) {
    // A restart still waiting is moot: the next start reads the current settings.
    launcher(cx).restart_seq += 1;
    if let Some(engine) = launcher(cx).engine.take() {
        engine.index.stop();
    }
}

/// Restarts indexing with the current settings (drives / exclusions changed) once they
/// have stopped changing for [`RESTART_DELAY`]. The saved index is reused when it still fits.
pub fn restart(cx: &mut App) {
    let l = launcher(cx);
    if l.engine.is_none() {
        return;
    }
    l.restart_seq += 1;
    let seq = l.restart_seq;
    cx.spawn(async move |cx| {
        cx.background_executor().timer(RESTART_DELAY).await;
        cx.update(|cx| {
            if launcher(cx).restart_seq == seq {
                restart_engine(cx, false);
            }
        });
    })
    .detach();
}

/// "Re-index now": walks every drive again (searches use the saved index meanwhile).
pub fn reindex(cx: &mut App) {
    // Also covers any restart still waiting.
    launcher(cx).restart_seq += 1;
    restart_engine(cx, true);
}

fn restart_engine(cx: &mut App, rescan: bool) {
    if launcher(cx).engine.is_some() {
        stop(cx);
        start_engine(cx, rescan);
        with_palette(cx, |p, _, cx| p.on_index_changed(cx));
    }
}

/// Re-reads the installed apps in the background (on start and when the palette opens).
fn refresh_apps(cx: &mut App) {
    let Some(engine) = launcher(cx).engine.as_mut() else { return };
    if engine.apps_refreshed.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
        return;
    }
    engine.apps_refreshed = Some(Instant::now());
    let target = engine.apps.clone();
    let (tx, rx) = async_channel::bounded(1);
    // Shell enumeration needs its own COM apartment.
    std::thread::spawn(move || {
        let _ = tx.send_blocking(apps::list());
    });
    cx.spawn(async move |cx| {
        if let Ok(list) = rx.recv().await {
            let changed = {
                let mut current = target.lock().unwrap();
                let changed = *current != list;
                *current = list;
                changed
            };
            if changed {
                cx.update(|cx| with_palette(cx, |p, _, cx| p.search_again(cx)));
            }
        }
    })
    .detach();
}

/// Re-reads Windows' Recent items (at most once a minute) for ranking.
fn refresh_recent(cx: &mut App) {
    let Some(engine) = launcher(cx).engine.as_mut() else { return };
    if engine.recent_refreshed.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
        return;
    }
    engine.recent_refreshed = Some(Instant::now());
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let map: HashMap<String, u64> = shell::recent_items(MAX_RECENT_ITEMS).into_iter().map(|(p, t)| (search::file_key(&p), t)).collect();
        let _ = tx.send_blocking(map);
    });
    cx.spawn(async move |cx| {
        if let Ok(map) = rx.recv().await {
            cx.update(|cx| {
                let Some(engine) = launcher(cx).engine.as_mut() else { return };
                if *engine.recent != map {
                    engine.recent = Arc::new(map);
                    with_palette(cx, |p, _, cx| p.search_again(cx));
                }
            });
        }
    })
    .detach();
}

/// The text for the index state.
fn index_status(cx: &App) -> String {
    let Some(engine) = cx.try_global::<Launcher>().and_then(|l| l.engine.as_ref()) else {
        return "Quickdraw is off: turn on \"Keep running in the notification area\" in Settings".into();
    };
    let s = engine.index.status();
    let n = thousands(s.items);
    match s.phase {
        Phase::Loading => "Loading the search index…".into(),
        Phase::Scanning { root } if root.is_empty() => format!("{n} items · checking for changes…"),
        Phase::Scanning { root } => format!("Indexing {root} — {n} items so far"),
        Phase::Ready => format!("{n} items indexed"),
    }
}

/// The index state for Settings: its text, and whether a scan is still running. `None`
/// while Quickdraw is off.
pub fn index_summary(cx: &App) -> Option<(String, bool)> {
    let engine = cx.try_global::<Launcher>().and_then(|l| l.engine.as_ref())?;
    let busy = !matches!(engine.index.status().phase, Phase::Ready);
    Some((index_status(cx), busy))
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ---- showing and hiding ---------------------------------------------------------------------

pub fn is_visible(cx: &App) -> bool {
    cx.try_global::<Launcher>().is_some_and(|l| l.visible)
}

/// The hotkey: shows the palette, or hides it if it's already in front.
pub fn toggle(cx: &mut App) {
    let in_front = cx.try_global::<Launcher>().and_then(|l| l.window.as_ref().map(|w| w.2)).is_some_and(win::is_foreground);
    if is_visible(cx) && in_front {
        hide(cx);
    } else {
        show(cx);
    }
}

pub fn show(cx: &mut App) {
    let dialog = if cx.global::<Prefs>().dialog_jump { crate::filedialog::foreground_dialog() } else { None };
    let Some((handle, palette, hwnd)) = ensure_window(cx) else { return };
    let l = launcher(cx);
    l.visible = true;
    l.dialog = dialog;
    refresh_apps(cx);
    refresh_recent(cx);
    let _ = handle.update(cx, |_, window, cx| palette.update(cx, |p, cx| p.on_show(window, cx)));
    let height = palette.read(cx).height();
    palette.update(cx, |p, _| p.shown_height = height);
    win::show_palette_hwnd(hwnd, WIDTH, height);
    debug(|| format!("shown, foreground={}", win::is_foreground(hwnd)));
    let _ = handle.update(cx, |_, window, cx| {
        window.activate_window();
        palette.update(cx, |p, cx| p.focus_input(window, cx));
    });
    // The first activation makes GPUI apply the window's creation bounds (input-high) in a
    // task queued just now, hiding the results; put it back afterwards.
    cx.spawn(async move |cx| {
        let height = cx.update(|cx| is_visible(cx).then(|| palette.read(cx).shown_height));
        if let Some(height) = height {
            win::replace_palette_hwnd(hwnd, WIDTH, height);
        }
    })
    .detach();
}

pub fn hide(cx: &mut App) {
    let l = launcher(cx);
    if !l.visible {
        return;
    }
    l.visible = false;
    l.hidden_seq += 1;
    let seq = l.hidden_seq;
    debug(|| "hidden".into());
    if let Some((_, _, hwnd)) = l.window {
        win::hide_peek_hwnd(hwnd);
    }
    with_palette(cx, |p, _, _| p.stop_ticker());
    cx.spawn(async move |cx| {
        cx.background_executor().timer(IDLE_TRIM).await;
        let _ = cx.update(|cx| {
            let l = launcher(cx);
            if l.visible || l.hidden_seq != seq {
                return;
            }
            with_palette(cx, |p, window, cx| p.icons.clear(window, cx));
            crate::trim_idle_memory(cx);
        });
    })
    .detach();
}

/// Builds the hidden palette window (also done ahead of time so the first hotkey is fast).
pub fn ensure_window(cx: &mut App) -> Option<(AnyWindowHandle, Entity<Palette>, isize)> {
    if let Some(w) = launcher(cx).window.clone() {
        if cx.windows().contains(&w.0) {
            return Some(w);
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(WIDTH), px(INPUT_HEIGHT + STATUS_HEIGHT)), cx))),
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
    let mut entity = None;
    let result = cx.open_window(options, |window, cx| {
        win::style_palette_window(window);
        hwnd = win::native_window_id(window);
        window.set_window_title("Quickdraw");
        window.on_window_should_close(cx, |_, cx| {
            // Alt+F4 hides it; it is reused. Defer so `hide` can update the palette entity
            // (stopping its ticker) after GPUI releases the window borrow.
            cx.defer(hide);
            false
        });
        let palette = cx.new(|cx| Palette::new(window, cx));
        entity = Some(palette.clone());
        palette
    });
    match result {
        Ok(handle) => {
            let w = (handle.into(), entity?, hwnd);
            launcher(cx).window = Some(w.clone());
            Some(w)
        }
        Err(e) => {
            eprintln!("folio: couldn't open the search window: {e}");
            None
        }
    }
}

// ---- the palette view -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Open,
    Location,
    Admin,
    OpenWith,
    Properties,
}

enum Row {
    Header(&'static str),
    Hit(usize),
}

/// A web search provider's icon: its image file (the built-in globe if it can't be read) or
/// its built-in icon, `size` pixels square.
pub fn web_icon(icon: &crate::web::ProviderIcon, size: f32, tint: Hsla, scale: f32, cx: &App) -> AnyElement {
    let asset = icon.asset();
    match icon.file() {
        Some(path) => {
            let logo = logo_for(asset, size, scale, cx);
            img(path.to_path_buf())
                .size(px(size))
                .flex_shrink_0()
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || icon_cell(asset, size, tint, logo.clone()))
                .into_any_element()
        }
        None => builtin_web_icon(asset, size, tint, scale, cx),
    }
}

thread_local! {
    /// Site logos rasterized at the size they're drawn: (asset, device pixels) → image.
    static LOGOS: std::cell::RefCell<HashMap<(&'static str, u32), Option<Arc<RenderImage>>>> = Default::default();
}

/// A site logo rendered at exactly `device_px` square. GPUI's own SVG images are rendered
/// large and shrunk on the GPU, which leaves jagged edges at icon sizes.
fn logo_image(asset: &'static str, device_px: u32, cx: &App) -> Option<Arc<RenderImage>> {
    LOGOS.with_borrow_mut(|cache| {
        cache
            .entry((asset, device_px))
            .or_insert_with(|| {
                let renderer = cx.svg_renderer();
                let bytes = crate::web::Assets.load(asset).ok().flatten()?;
                let svg = renderer.parse_svg(&bytes).ok()?;
                let size = Size { width: DevicePixels(device_px as i32), height: DevicePixels(device_px as i32) };
                renderer.render_parsed(&svg, SvgSize::Size(size)).ok()
            })
            .clone()
    })
}

/// A built-in icon in a `size`-pixel box: a site logo in its own colours, anything else
/// tinted with `tint`.
pub fn builtin_web_icon(asset: &'static str, size: f32, tint: Hsla, scale: f32, cx: &App) -> AnyElement {
    icon_cell(asset, size, tint, logo_for(asset, size, scale, cx))
}

/// Large rows leave a margin around a logo, like the outline icons' own padding.
fn logo_size(size: f32) -> f32 {
    if size > 20. { size - 6. } else { size }
}

/// The rendered logo for `asset` (if it is one) at `size` logical pixels.
fn logo_for(asset: &'static str, size: f32, scale: f32, cx: &App) -> Option<Arc<RenderImage>> {
    if !crate::web::is_logo(asset) {
        return None;
    }
    let device = (logo_size(size) * scale).round().max(1.) as u32;
    logo_image(asset, device, cx)
}

fn icon_cell(asset: &'static str, size: f32, tint: Hsla, logo: Option<Arc<RenderImage>>) -> AnyElement {
    let cell = div().size(px(size)).flex().items_center().justify_center().flex_shrink_0();
    match logo {
        Some(image) => cell.child(img(image).size(px(logo_size(size)))).into_any_element(),
        None => cell.child(Icon::new(IconName::File).path(asset).text_color(tint)).into_any_element(),
    }
}

/// Whether the results hold something the query clearly meant: an app or collection (only
/// strong matches are listed there), or a file or folder whose name equals or starts with the
/// query (`-`, `_` and `.` count as spaces). Queries using filter terms, wildcards or folder
/// paths are about files, so they count as matched too.
fn strong_match(r: &Results) -> bool {
    let norm = |s: &str| s.to_lowercase().replace(['-', '_', '.'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let q = norm(&r.query);
    if q.is_empty() || !r.collections.is_empty() || !r.apps.is_empty() {
        return true;
    }
    let filtered = r.query.contains(['\\', '*', '?']) || r.query.split_whitespace().any(|w| w.contains(':'));
    filtered || r.files.iter().any(|h| norm(&h.name).starts_with(&q))
}

/// The result that searches `provider` for `q` (opens the site for an empty `q`).
fn web_hit(provider: &crate::web::WebProvider, q: &str) -> Hit {
    let url = crate::web::search_url(&provider.url, q);
    Hit {
        kind: HitKind::Web { provider: provider.id, url: url.clone(), icon: provider.icon.clone() },
        name: crate::web::label(&provider.title, q),
        path: None,
        detail: url,
        highlight: Vec::new(),
        score: 0,
    }
}

pub struct Palette {
    input: Entity<InputState>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    icons: Icons,
    query: String,
    results: Results,
    /// Showing recent launches (empty query).
    recent: bool,
    selected: usize,
    hovered: Option<usize>,
    message: Option<String>,
    press: Option<(usize, Point<Pixels>)>,
    /// Height last given to the window (logical pixels).
    shown_height: f32,
    searched_at: Instant,
    /// Palette usage for ranking (rebuilt after each launch).
    usage: Option<Arc<search::Usage>>,
    /// An action asked for before the current query's results arrived (run when they do).
    pending: Option<How>,
    _subscriptions: Vec<Subscription>,
    _ticker: Option<Task<()>>,
}

impl Palette {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Quickdraw: search files, folders and apps"));
        let input_events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::Change = event {
                this.on_query_changed(cx);
            }
        });
        // Clicking anywhere else dismisses it, like the Start menu.
        let activation = cx.observe_window_activation(window, |_, window, cx| {
            debug(|| format!("active={}", window.is_window_active()));
            if !window.is_window_active() {
                cx.defer(hide);
            }
        });
        Self {
            input,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            icons: Icons::new(),
            query: String::new(),
            results: Results::default(),
            recent: true,
            selected: 0,
            hovered: None,
            message: None,
            press: None,
            shown_height: INPUT_HEIGHT + STATUS_HEIGHT,
            searched_at: Instant::now(),
            usage: None,
            pending: None,
            _subscriptions: vec![input_events, activation],
            _ticker: None,
        }
    }

    fn start_ticker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self._ticker.is_some() {
            return;
        }
        let handle = window.window_handle();
        self._ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(60)).await;
                let alive = handle.update(cx, |_, window, cx| {
                    this.update(cx, |p, cx| {
                        if is_visible(cx) && p.icons.pump(window, cx) {
                            cx.notify();
                        }
                    })
                });
                if !matches!(alive, Ok(Ok(()))) {
                    break;
                }
            }
        }));
    }

    fn stop_ticker(&mut self) {
        self._ticker = None;
    }

    fn hits(&self) -> impl Iterator<Item = &Hit> {
        let r = &self.results;
        let (first, last): (&[Hit], &[Hit]) = if r.web_first { (&r.web, &[]) } else { (&[], &r.web) };
        first.iter().chain(&r.collections).chain(&r.apps).chain(&r.files).chain(&r.more_apps).chain(last)
    }

    fn hit(&self, i: usize) -> Option<&Hit> {
        self.hits().nth(i)
    }

    fn hit_count(&self) -> usize {
        self.results.collections.len() + self.results.apps.len() + self.results.files.len() + self.results.more_apps.len() + self.results.web.len()
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut i = 0;
        let mut section = |rows: &mut Vec<Row>, title: &'static str, n: usize| {
            if n > 0 {
                rows.push(Row::Header(title));
                rows.extend((i..i + n).map(Row::Hit));
                i += n;
            }
        };
        if self.recent {
            section(&mut rows, "Recent", self.hit_count());
        } else if self.hit_count() == self.results.web.len() {
            // A keyword's search (or only the fallback): no heading needed.
            rows.extend((0..self.results.web.len()).map(Row::Hit));
        } else {
            if self.results.web_first {
                section(&mut rows, "Web", self.results.web.len());
            }
            section(&mut rows, "Collections", self.results.collections.len());
            section(&mut rows, "Apps", self.results.apps.len());
            section(&mut rows, "Files and folders", self.results.files.len());
            section(&mut rows, "More apps", self.results.more_apps.len());
            if !self.results.web_first {
                section(&mut rows, "Web", self.results.web.len());
            }
        }
        rows
    }

    fn list_height(&self) -> f32 {
        let rows = self.rows();
        if rows.is_empty() {
            return if self.query.trim().is_empty() { 0. } else { ROW_HEIGHT };
        }
        rows.iter().map(|r| if matches!(r, Row::Header(_)) { HEADER_HEIGHT } else { ROW_HEIGHT }).sum::<f32>().min(MAX_LIST_HEIGHT) + 8.
    }

    /// Logical window height for the current contents.
    pub fn height(&self) -> f32 {
        INPUT_HEIGHT + self.list_height() + STATUS_HEIGHT
    }

    fn on_show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.message = None;
        self.press = None;
        self.icons.pump(window, cx);
        self.start_ticker(window, cx);
        if self.query.trim().is_empty() {
            self.show_recent(cx);
        } else {
            self.search_again(cx);
        }
        self.input.update(cx, |s, cx| s.select_all(window, cx));
        cx.notify();
    }

    fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| {
            s.select_all(window, cx);
            s.focus(window, cx);
        });
    }

    fn search_context(&mut self, cx: &App) -> search::Context {
        let p = cx.global::<Prefs>();
        let recent = cx.try_global::<Launcher>().and_then(|l| l.engine.as_ref()).map(|e| e.recent.clone()).unwrap_or_default();
        if self.usage.as_ref().is_some_and(|u| !Arc::ptr_eq(&u.recent, &recent)) {
            self.usage = None;
        }
        let usage = self
            .usage
            .get_or_insert_with(|| Arc::new(search::Usage { launches: p.launches.clone(), picks: p.picks.clone(), recent }))
            .clone();
        let collections = Arc::new(
            p.collections
                .iter()
                .map(|w| search::CollectionInfo { id: w.id, name: w.name.clone(), folders: w.folders.len(), icon: w.icon_path(), color: w.rgb() })
                .collect(),
        );
        search::Context { visibility: p.visibility(), home: dirs::home_dir(), usage, collections }
    }

    /// Whether the results on screen are for an older query (or still the recent list).
    fn results_stale(&self) -> bool {
        !self.query.trim().is_empty() && (self.recent || self.results.query != self.query)
    }

    fn on_query_changed(&mut self, cx: &mut Context<Self>) {
        self.query = self.input.read(cx).value().to_string();
        self.message = None;
        self.pending = None;
        if self.query.trim().is_empty() {
            self.show_recent(cx);
        } else {
            self.search_again(cx);
        }
        cx.notify();
    }

    /// Runs the current query again (new keystroke, index or app list changed).
    fn search_again(&mut self, cx: &mut Context<Self>) {
        if self.query.trim().is_empty() {
            return;
        }
        // A provider's keyword: only its web search is shown (built here; nothing to wait for).
        let keyword = {
            let p = cx.global::<Prefs>();
            crate::web::match_keyword(&self.query, &p.web_providers).map(|(provider, q)| web_hit(provider, q))
        };
        if let Some(hit) = keyword {
            let results = Results { query: self.query.clone(), web: vec![hit], ..Default::default() };
            self.on_results(results, cx);
            return;
        }
        let ctx = self.search_context(cx);
        if let Some(engine) = cx.try_global::<Launcher>().and_then(|l| l.engine.as_ref()) {
            engine.searcher.search(self.query.clone(), ctx);
            self.searched_at = Instant::now();
        }
    }

    fn show_recent(&mut self, cx: &mut Context<Self>) {
        let recent: Vec<Hit> = cx
            .global::<Prefs>()
            .recent_launches
            .iter()
            .map(|r| Hit {
                kind: match &r.app_id {
                    Some(id) => HitKind::App(apps::App { name: r.name.clone(), id: id.clone(), target: r.path.clone() }),
                    None => HitKind::File { is_dir: r.is_dir },
                },
                name: r.name.clone(),
                path: r.path.clone(),
                detail: match (&r.app_id, &r.path) {
                    (Some(_), _) => "App".into(),
                    (None, Some(p)) => p.parent().map(|d| d.display().to_string()).unwrap_or_default(),
                    _ => String::new(),
                },
                highlight: Vec::new(),
                score: 0,
            })
            .collect();
        self.results = Results { query: String::new(), files: recent, ..Default::default() };
        self.recent = true;
        self.selected = 0;
        self.scroll.scroll_to_item(0);
    }

    fn on_results(&mut self, mut r: Results, cx: &mut Context<Self>) {
        if r.query != self.query {
            return;
        }
        if r.web.is_empty() {
            if let Some(provider) = cx.global::<Prefs>().web_fallback_provider() {
                r.web.push(web_hit(provider, &r.query));
                // Nothing worth opening: Enter searches the web instead.
                r.web_first = !strong_match(&r);
            }
        }
        // Keep the selected item selected when the same query is refreshed.
        let keep = (!self.recent && r.query == self.results.query).then(|| self.hit(self.selected).map(Hit::key)).flatten();
        self.results = r;
        self.recent = false;
        self.selected = keep.and_then(|k| self.hits().position(|h| h.key() == k)).unwrap_or(0);
        if self.selected == 0 {
            self.scroll.scroll_to_item(0);
        }
        cx.notify();
        if let Some(how) = self.pending.take() {
            self.act(self.selected, how, cx);
        }
    }

    fn on_index_changed(&mut self, cx: &mut Context<Self>) {
        if is_visible(cx) && self.searched_at.elapsed() > Duration::from_millis(1500) {
            self.search_again(cx);
        }
        cx.notify();
    }

    fn select(&mut self, i: usize, cx: &mut Context<Self>) {
        let n = self.hit_count();
        if n == 0 {
            return;
        }
        self.selected = i.min(n - 1);
        // Scroll to the row (headers count as children too).
        if let Some(row) = self.rows().iter().position(|r| matches!(r, Row::Hit(h) if *h == self.selected)) {
            // Show the section title above the first item.
            self.scroll.scroll_to_item(if self.selected == 0 { 0 } else { row });
        }
        cx.notify();
    }

    fn close(&mut self, _: &PaletteClose, _: &mut Window, cx: &mut Context<Self>) {
        cx.defer(hide);
    }

    fn next(&mut self, _: &PaletteNext, _: &mut Window, cx: &mut Context<Self>) {
        let n = self.hit_count();
        if n > 0 {
            self.select((self.selected + 1) % n, cx);
        }
    }

    fn prev(&mut self, _: &PalettePrev, _: &mut Window, cx: &mut Context<Self>) {
        let n = self.hit_count();
        if n > 0 {
            self.select((self.selected + n - 1) % n, cx);
        }
    }

    fn page_down(&mut self, _: &PalettePageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected + 8, cx);
    }

    fn page_up(&mut self, _: &PalettePageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_sub(8), cx);
    }

    fn open(&mut self, _: &PaletteOpen, _: &mut Window, cx: &mut Context<Self>) {
        self.act_when_ready(How::Open, cx);
    }

    fn open_location(&mut self, _: &PaletteOpenLocation, _: &mut Window, cx: &mut Context<Self>) {
        self.act_when_ready(How::Location, cx);
    }

    fn run_as_admin(&mut self, _: &PaletteRunAsAdmin, _: &mut Window, cx: &mut Context<Self>) {
        self.act_when_ready(How::Admin, cx);
    }

    fn open_with(&mut self, _: &PaletteOpenWith, _: &mut Window, cx: &mut Context<Self>) {
        self.act_when_ready(How::OpenWith, cx);
    }

    fn properties(&mut self, _: &PaletteProperties, _: &mut Window, cx: &mut Context<Self>) {
        self.act_when_ready(How::Properties, cx);
    }

    fn copy_path(&mut self, _: &PaletteCopyPath, _: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hit(self.selected).cloned() else { return };
        if matches!(hit.kind, HitKind::Collection { .. }) {
            self.fail("A collection has no single path to copy.", cx);
            return;
        }
        if let HitKind::Web { url, .. } = &hit.kind {
            cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
            cx.defer(hide);
            return;
        }
        match &hit.path {
            Some(p) => {
                cx.write_to_clipboard(ClipboardItem::new_string(p.display().to_string()));
                cx.defer(hide);
            }
            None => self.fail("Windows doesn't say where this app is installed.", cx),
        }
    }

    fn context_menu_key(&mut self, _: &PaletteContextMenu, window: &mut Window, cx: &mut Context<Self>) {
        let at = point(px(48.), px(INPUT_HEIGHT));
        self.context_menu(self.selected, at, window, cx);
    }

    fn context_menu(&mut self, i: usize, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.hit(i).is_some_and(|h| matches!(h.kind, HitKind::Collection { .. } | HitKind::Web { .. })) {
            return;
        }
        let Some(path) = self.hit(i).and_then(|h| h.path.clone()) else {
            self.fail("This app has no file to show a menu for.", cx);
            return;
        };
        let (x, y) = win::client_to_screen(window, at);
        // The menu takes the keyboard, which closes the palette; the menu stays.
        shell::show_shell_menu(shell::MenuTarget::Items(vec![path]), x, y, false, |_| {});
    }

    /// Keyboard actions wait for the current query's results, so Enter never opens a result
    /// of what was typed before.
    fn act_when_ready(&mut self, how: How, cx: &mut Context<Self>) {
        let engine_on = cx.try_global::<Launcher>().is_some_and(|l| l.engine.is_some());
        if engine_on && self.results_stale() {
            self.pending = Some(how);
            return;
        }
        self.act(self.selected, how, cx);
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.message = Some(message.into());
        cx.notify();
    }

    /// Notes a pick at list position `rank` in the local pick log (for measuring ranking).
    fn log_pick(&self, hit: &Hit, rank: usize) {
        if !self.recent {
            search::log_pick(&self.results.query, rank, self.hit_count(), &hit.key(), search::now_secs());
        }
    }

    fn record(&mut self, hit: &Hit, rank: usize, cx: &mut App) {
        self.log_pick(hit, rank);
        let launch = RecentLaunch {
            key: hit.key(),
            name: hit.name.clone(),
            path: hit.path.clone(),
            app_id: match &hit.kind {
                HitKind::App(a) => Some(a.id.clone()),
                HitKind::File { .. } | HitKind::Collection { .. } | HitKind::Web { .. } => None,
            },
            is_dir: matches!(hit.kind, HitKind::File { is_dir: true }),
        };
        let query = if self.recent { String::new() } else { self.results.query.clone() };
        cx.update_global::<Prefs, _>(|p, _| p.record_launch(launch, &query, search::now_secs()));
        cx.global::<Prefs>().save();
        self.usage = None;
    }

    /// Runs an action on result `i`.
    fn act(&mut self, i: usize, how: How, cx: &mut Context<Self>) {
        let Some(hit) = self.hit(i).cloned() else { return };
        // Web searches: every action opens the address in the default browser. Never recorded
        // (recent list, usage or pick log), so search words aren't kept.
        if let HitKind::Web { url, .. } = &hit.kind {
            let url = url.clone();
            let (tx, rx) = async_channel::bounded(1);
            std::thread::spawn(move || {
                let _ = tx.send_blocking(win::shell_open(&url));
            });
            cx.defer(hide);
            cx.spawn(async move |this, cx| {
                let Ok(Err(e)) = rx.recv().await else { return };
                if e == "Cancelled." {
                    return;
                }
                let _ = this.update(cx, |p, cx| {
                    p.message = Some(format!("Couldn't open the browser: {e}"));
                    cx.defer(show);
                });
            })
            .detach();
            return;
        }
        // Collections: Enter shows the collection in the sidebar; Ctrl+Enter opens all its
        // folders in tabs. Not added to the recent list (that holds files and apps), but the
        // pick still ranks it higher next time.
        if let HitKind::Collection { id, .. } = hit.kind {
            let tabs = match how {
                How::Open => false,
                How::Location => true,
                _ => {
                    self.fail("That works on files and apps, not collections.", cx);
                    return;
                }
            };
            self.log_pick(&hit, i);
            let query = self.results.query.clone();
            cx.update_global::<Prefs, _>(|p, _| {
                let q = search::pick_query(&query);
                let now = search::now_secs();
                let stat = p.launches.entry(hit.key()).or_default();
                stat.count += 1;
                stat.last = now;
                if !q.is_empty() {
                    match p.picks.iter_mut().find(|x| x.query == q && x.key == hit.key()) {
                        Some(x) => {
                            x.count += 1;
                            x.last = now;
                        }
                        None => p.picks.push(crate::prefs::Pick { query: q, key: hit.key(), count: 1, last: now }),
                    }
                }
            });
            cx.global::<Prefs>().save();
            self.usage = None;
            cx.defer(move |cx| {
                hide(cx);
                crate::show_collection(id, tabs, cx);
            });
            return;
        }
        let app = match &hit.kind {
            HitKind::App(a) => Some(a.clone()),
            HitKind::File { .. } | HitKind::Collection { .. } | HitKind::Web { .. } => None,
        };
        let is_dir = matches!(hit.kind, HitKind::File { is_dir: true });
        // Opened from a file dialog: Enter fills the dialog in (apps still launch).
        let dialog = cx.try_global::<Launcher>().and_then(|l| l.dialog);
        if let (How::Open, Some(dialog), Some(path), None) = (how, dialog, hit.path.clone(), &app) {
            self.record(&hit, i, cx);
            cx.defer(hide);
            std::thread::spawn(move || {
                if let Err(e) = crate::filedialog::send_path(dialog, &path, is_dir) {
                    eprintln!("folio: {e}");
                    crate::filedialog::beep();
                }
            });
            return;
        }
        // In-process actions.
        match how {
            How::Open if is_dir => {
                if let Some(p) = hit.path.clone() {
                    self.record(&hit, i, cx);
                    cx.defer(move |cx| {
                        hide(cx);
                        crate::open_in_tab(Location::Dir(p), None, cx);
                    });
                }
                return;
            }
            How::Location => {
                let Some(p) = hit.path.clone() else {
                    self.fail("Windows doesn't say where this app is installed.", cx);
                    return;
                };
                let Some(parent) = p.parent().map(Path::to_path_buf) else { return };
                self.record(&hit, i, cx);
                cx.defer(move |cx| {
                    hide(cx);
                    crate::open_in_tab(Location::Dir(parent), Some(p), cx);
                });
                return;
            }
            How::Properties => {
                let Some(p) = hit.path.clone() else {
                    self.fail("Windows doesn't say where this app is installed.", cx);
                    return;
                };
                cx.defer(hide);
                if let Err(e) = win::show_properties(&p) {
                    self.fail(e, cx);
                }
                return;
            }
            How::OpenWith if app.is_some() || is_dir => {
                self.fail("Open with is for files.", cx);
                return;
            }
            _ => {}
        }
        // Shell launches block briefly: hide first (so the app comes up in front), run them
        // on their own thread, and come back with the reason if they fail.
        let target: String = match (&app, &hit.path) {
            (Some(a), _) => a.launch_path(),
            (None, Some(p)) => p.display().to_string(),
            (None, None) => return,
        };
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let r = match how {
                How::Admin => win::run_as_admin(&target),
                How::OpenWith => win::open_with(Path::new(&target)),
                // A running app: bring its window forward rather than start another copy.
                _ if app.as_ref().is_some_and(|a| win::activate_app_window(&a.id, a.target.as_deref())) => Ok(()),
                _ if target.starts_with("shell:") => win::shell_open(&target),
                _ => win::open_default(Path::new(&target)),
            };
            let _ = tx.send_blocking(r);
        });
        cx.defer(hide);
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |p, cx| match result {
                Ok(()) => p.record(&hit, i, cx),
                Err(e) if e == "Cancelled." => {}
                Err(e) => {
                    p.message = Some(format!("Couldn't open {}: {e}", hit.name));
                    cx.defer(show);
                }
            });
        })
        .detach();
    }

    /// Keeps the native window as tall as the contents. Native resizing re-enters GPUI's
    /// window procedure, so it runs after this update.
    fn sync_height(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let height = self.height();
        if (height - self.shown_height).abs() > 0.5 {
            self.shown_height = height;
            let hwnd = win::native_window_id(window);
            let scale = window.scale_factor();
            cx.spawn(async move |_, _| win::resize_palette_hwnd(hwnd, WIDTH, height, scale)).detach();
        }
    }

    fn icon_for(&mut self, hit: &Hit, scale: f32, muted: Hsla, cx: &App) -> AnyElement {
        if let HitKind::Collection { icon, color, .. } = hit.kind {
            let tint: Hsla = color.map_or(muted, |c| rgb(c).into());
            return div()
                .size(px(ICON_SIZE))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(Icon::new(IconName::File).path(icon).text_color(tint))
                .into_any_element();
        }
        if let HitKind::Web { icon, .. } = &hit.kind {
            return web_icon(icon, ICON_SIZE, muted, scale, cx);
        }
        let source = match (&hit.kind, &hit.path) {
            (HitKind::App(a), _) => Some(Source::Item { path: PathBuf::from(a.launch_path()), mode: ImageMode::Icon, modified: None }),
            (HitKind::File { is_dir }, Some(p)) => Some(icons::path_source(p, *is_dir)),
            _ => None,
        };
        let dev = icons::bucket(ICON_SIZE * scale);
        if let Some(image) = source.and_then(|s| self.icons.get(s, dev)) {
            return img(image).w(px(ICON_SIZE)).h(px(ICON_SIZE)).flex_shrink_0().into_any_element();
        }
        let name = match hit.kind {
            HitKind::App(_) => IconName::LayoutDashboard,
            HitKind::File { is_dir: true } => IconName::Folder,
            HitKind::File { is_dir: false } | HitKind::Collection { .. } | HitKind::Web { .. } => IconName::File,
        };
        div()
            .size(px(ICON_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(Icon::new(name).text_color(muted))
            .into_any_element()
    }

    fn hints(&self, cx: &App) -> &'static str {
        let dialog = cx.try_global::<Launcher>().is_some_and(|l| l.dialog.is_some());
        match self.hit(self.selected).map(|h| &h.kind) {
            Some(HitKind::File { is_dir: true }) if dialog => "Enter show in the dialog · Ctrl+Enter show in parent",
            Some(HitKind::File { .. }) if dialog => "Enter pick in the dialog · Ctrl+Enter show in Folio",
            Some(HitKind::App(_)) => "Enter open · Ctrl+Shift+Enter as admin · Ctrl+Enter file location",
            Some(HitKind::Collection { .. }) => "Enter show in the sidebar · Ctrl+Enter open all in tabs",
            Some(HitKind::Web { .. }) => "Enter search in the browser · Ctrl+Shift+C copy address",
            Some(HitKind::File { is_dir: true }) => "Enter open in Folio · Ctrl+Enter show in parent · Ctrl+Shift+C copy path",
            Some(HitKind::File { .. }) => "Enter open · Ctrl+Enter show in Folio · Shift+Enter open with",
            None => "Esc close",
        }
    }
}

impl Focusable for Palette {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_height(window, cx);
        window.set_rem_size(cx.theme().font_size);
        let theme = cx.theme();
        let (bg, border, muted, fg, accent, active, hover) =
            (theme.popover, theme.border, theme.muted_foreground, theme.foreground, theme.primary, theme.list_active, theme.list_hover);
        // A darker panel than other popovers, so it stands out over whatever is behind it.
        let bg = if theme.is_dark() { Hsla { l: bg.l * 0.6, ..bg } } else { bg };
        let font = theme.font_family.clone();
        let scale = window.scale_factor();

        let rows = self.rows();
        let mut list = div().id("palette-results").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).py_1();
        if rows.is_empty() && !self.query.trim().is_empty() {
            let text = if cx.try_global::<Launcher>().is_some_and(|l| l.engine.is_some()) { "No matches" } else { "Quickdraw is off" };
            list = list.child(h_flex().h(px(ROW_HEIGHT)).px_4().text_sm().text_color(muted).child(text));
        }
        for row in rows {
            match row {
                Row::Header(title) => {
                    list = list.child(h_flex().h(px(HEADER_HEIGHT)).px_4().pt_1().text_xs().text_color(muted).child(title));
                }
                Row::Hit(i) => {
                    let Some(hit) = self.hit(i).cloned() else { continue };
                    let icon = self.icon_for(&hit, scale, muted, cx);
                    let highlights: Vec<_> = hit
                        .highlight
                        .iter()
                        .filter(|r| r.end <= hit.name.len() && hit.name.is_char_boundary(r.start) && hit.name.is_char_boundary(r.end))
                        .map(|r| (r.clone(), HighlightStyle { color: Some(accent), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() }))
                        .collect();
                    let name = StyledText::new(hit.name.clone()).with_highlights(highlights);
                    let selected = i == self.selected;
                    let kind = match hit.kind {
                        HitKind::App(_) => "App",
                        HitKind::File { is_dir: true } => "Folder",
                        HitKind::File { is_dir: false } => "",
                        HitKind::Collection { .. } => "Collection",
                        HitKind::Web { .. } => "Web",
                    };
                    let draggable = matches!(hit.kind, HitKind::File { .. }) && hit.path.is_some();
                    list = list.child(
                        h_flex()
                            .id(("hit", i))
                            .h(px(ROW_HEIGHT))
                            .mx_1()
                            .px_3()
                            .gap_3()
                            .rounded(px(6.))
                            .when(selected, |d| d.bg(active))
                            .when(!selected && self.hovered == Some(i), |d| d.bg(hover))
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                this.hovered = if *hovered { Some(i) } else { this.hovered.filter(|h| *h != i) };
                                cx.notify();
                            }))
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.press = Some((i, ev.position));
                                this.selected = i;
                                cx.notify();
                            }))
                            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, _| {
                                // Dragging a result out drops the file into other apps.
                                let Some((pi, start)) = this.press else { return };
                                if pi != i || !ev.dragging() || !draggable {
                                    return;
                                }
                                let d = ev.position - start;
                                if f32::from(d.x).abs() + f32::from(d.y).abs() < 6. {
                                    return;
                                }
                                this.press = None;
                                if let Some(p) = this.hit(i).and_then(|h| h.path.clone()) {
                                    win::start_drag_out(vec![p], || {}, || {});
                                }
                            }))
                            .on_mouse_up(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                if this.press.take().is_some_and(|(pi, _)| pi == i) {
                                    this.act(i, How::Open, cx);
                                }
                            }))
                            .on_mouse_down(MouseButton::Right, cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                this.selected = i;
                                this.context_menu(i, ev.position, window, cx);
                            }))
                            .child(icon)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(name))
                                    .when(!hit.detail.is_empty() && kind != "App", |d| {
                                        d.child(div().text_xs().text_color(muted).truncate().child(hit.detail.clone()))
                                    }),
                            )
                            .when(!kind.is_empty(), |d| d.child(div().flex_shrink_0().text_xs().text_color(muted).child(kind))),
                    );
                }
            }
        }

        let hotkey_problem = cx.try_global::<crate::Resident>().and_then(|r| r.hotkey_error.clone());
        let status = match (&self.message, hotkey_problem) {
            (Some(m), _) => m.clone(),
            (None, Some(problem)) => format!("{} isn't available: {problem}", cx.global::<Prefs>().hotkey),
            (None, None) => index_status(cx),
        };
        let has_list = self.list_height() > 0.;
        v_flex()
            .id("palette")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::close))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::prev))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::open_location))
            .on_action(cx.listener(Self::run_as_admin))
            .on_action(cx.listener(Self::open_with))
            .on_action(cx.listener(Self::properties))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::context_menu_key))
            .size_full()
            .font_family(font)
            .text_color(fg)
            .bg(bg)
            .border_1()
            .border_color(border)
            .rounded(px(10.))
            .overflow_hidden()
            .child(
                h_flex()
                    .h(px(INPUT_HEIGHT))
                    .flex_shrink_0()
                    .px_4()
                    .gap_3()
                    .when(has_list, |d| d.border_b_1().border_color(border))
                    .child(Icon::new(IconName::Search).text_color(muted))
                    .child(div().flex_1().min_w_0().text_lg().child(Input::new(&self.input).appearance(false))),
            )
            .when(has_list, |d| d.child(list))
            .child(
                h_flex()
                    .h(px(STATUS_HEIGHT))
                    .flex_shrink_0()
                    .px_4()
                    .gap_4()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .child(div().flex_shrink_0().child(self.hints(cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    use crate::search::{Hit, HitKind, Results};

    #[test]
    fn web_fallback_goes_first_without_a_strong_match() {
        let file = |name: &str| Hit {
            kind: HitKind::File { is_dir: false },
            name: name.into(),
            path: None,
            detail: String::new(),
            highlight: Vec::new(),
            score: 0,
        };
        let results = |query: &str, files: &[&str]| Results { query: query.into(), files: files.iter().map(|n| file(n)).collect(), ..Default::default() };
        let strong = |query: &str, files: &[&str]| super::strong_match(&results(query, files));
        assert!(strong("annual rep", &["Annual-Report_2024.pdf"]));
        assert!(strong("readme", &["notes.txt", "README.md"]));
        assert!(!strong("how to boil eggs", &["boil.txt", "eggs-how-to.md"]));
        assert!(!strong("port", &["report.pdf"]), "a match inside a word isn't strong");
        assert!(!strong("xyz", &[]));
        // File searches never put the web first.
        assert!(strong("ext:pdf tax", &[]));
        assert!(strong("proj\\readme", &[]));
        assert!(strong("*.log", &[]));
        // An app or collection match is strong.
        let mut r = results("chrom", &[]);
        r.apps.push(file("Google Chrome"));
        assert!(super::strong_match(&r));
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(super::thousands(0), "0");
        assert_eq!(super::thousands(999), "999");
        assert_eq!(super::thousands(1234567), "1,234,567");
    }
}
