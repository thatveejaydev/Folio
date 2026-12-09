// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod apps;
mod explorer;
mod filedialog;
mod fs;
mod hotkey;
mod icons;
mod index;
mod instance;
mod launcher;
mod media;
mod ops;
mod panes;
mod pdf;
mod prefs;
mod search;
mod settings;
mod preview;
mod shell;
mod tray;
mod update;
mod view;
mod wic;
mod volume;
mod web;
mod win;

use std::path::PathBuf;

use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::*;

use crate::fs::Location;
use crate::instance::Request;
use crate::prefs::{Prefs, ThemePref, WindowPlacement};
use crate::tray::AgentEvent;

/// Applies the theme preference (System follows Windows' app mode).
pub fn apply_theme(t: ThemePref, window: Option<&mut Window>, cx: &mut App) {
    match t {
        ThemePref::System => Theme::sync_system_appearance(window, cx),
        ThemePref::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemePref::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    if cx.global::<Theme>().mode.is_dark() {
        Theme::update(cx, explorer_dark);
    }
    // Text on red surfaces (danger buttons, the title bar's close button): white, not a red tint.
    Theme::update(cx, |t| {
        t.danger_foreground = gpui::white();
        t.button_danger_foreground = gpui::white();
        // Focused inputs (and other kit controls) get a thin 1px border in the ring colour
        // instead of the thick translucent halo drawn around them.
        t.focus_ring = false;
    });
}

/// Windows 11 File Explorer's dark palette (sampled from Explorer itself): a #202020 tab
/// strip, #2c2c2c active tab and address row, #383838 boxes, #191919 panes, #333333 selection.
fn explorer_dark(t: &mut Theme) {
    let c = |hex: u32| -> Hsla { rgb(hex).into() };
    t.background = c(0x191919);
    t.foreground = c(0xffffff);
    t.muted_foreground = c(0xa6a6a6);
    t.muted = c(0x2c2c2c);
    t.border = c(0x2e2e2e);
    t.input = c(0x383838);
    t.secondary = c(0x383838);
    t.secondary_hover = c(0x3f3f3f);
    t.secondary_active = c(0x333333);
    t.popover = c(0x2c2c2c);
    t.colors.list = c(0x191919);
    t.list_hover = c(0x2d2d2d);
    t.list_active = c(0x333333);
    t.sidebar = c(0x191919);
    t.sidebar_border = c(0x3a3a3a);
    t.sidebar_accent = c(0x2d2d2d);
    t.title_bar = c(0x202020);
    t.title_bar_border = c(0x202020);
    t.tab_bar = c(0x202020);
    t.tab = c(0x202020);
    t.tab_active = c(0x2c2c2c);
    t.status_bar = c(0x1c1c1c);
    t.status_bar_border = c(0x1c1c1c);
    t.window_border = c(0x2e2e2e);
}

/// Whether a saved window rectangle is still usable: big enough and with its title bar
/// on one of the current displays (monitors may have been unplugged or rearranged).
pub fn placement_visible(p: &WindowPlacement, displays: &[Bounds<Pixels>]) -> bool {
    if p.width < 300. || p.height < 200. || !p.x.is_finite() || !p.y.is_finite() {
        return false;
    }
    // A strip of the title bar (not the corners) must be reachable.
    let title = Bounds::new(point(px(p.x + 40.), px(p.y)), size(px((p.width - 80.).max(40.)), px(30.)));
    displays.iter().any(|d| d.intersects(&title))
}

fn window_options(cx: &App) -> WindowOptions {
    let default = || WindowBounds::Windowed(Bounds::centered(None, size(px(1200.), px(780.)), cx));
    let displays: Vec<Bounds<Pixels>> = cx.displays().iter().map(|d| d.bounds()).collect();
    // Only the first window takes the saved spot; later ones cascade from the default.
    let first = explorer_windows(cx).is_empty();
    let saved = cx.global::<Prefs>().window.filter(|p| first && placement_visible(p, &displays));
    let bounds = match saved {
        Some(p) => {
            let b = Bounds::new(point(px(p.x), px(p.y)), size(px(p.width), px(p.height)));
            if p.maximized { WindowBounds::Maximized(b) } else { WindowBounds::Windowed(b) }
        }
        None => default(),
    };
    WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(720.), px(420.))),
        ..TitleBar::window_options()
    }
}

/// Process-wide state for running in the background (tray, hotkey, forwarded launches).
#[derive(Default)]
pub struct Resident {
    /// Keep running (in the tray) when the last window closes.
    pub enabled: bool,
    /// Quit was chosen while a window was still finishing operations: quit once the last
    /// window closes.
    pub quitting: bool,
    pub explorers: Vec<(AnyWindowHandle, WeakEntity<explorer::Explorer>)>,
    /// Why the global hotkey couldn't be registered, if it couldn't.
    pub hotkey_error: Option<String>,
    /// This is the session's main Folio process (others forward to it), so it may own the
    /// tray icon and hotkey.
    pub primary: bool,
}

impl Global for Resident {}

/// Open Explorer windows, most recently opened last.
pub fn explorer_windows(cx: &App) -> Vec<(AnyWindowHandle, Entity<explorer::Explorer>)> {
    // A closed window leaves `cx.windows()` before its view is released.
    let open = cx.windows();
    cx.try_global::<Resident>()
        .map(|r| r.explorers.iter().filter(|(h, _)| open.contains(h)).filter_map(|(h, e)| Some((*h, e.upgrade()?))).collect())
        .unwrap_or_default()
}

fn register_explorer(handle: AnyWindowHandle, entity: &Entity<explorer::Explorer>, cx: &mut App) {
    let weak = entity.downgrade();
    if cx.has_global::<Resident>() {
        let r = cx.global_mut::<Resident>();
        r.explorers.retain(|(_, e)| e.upgrade().is_some());
        r.explorers.push((handle, weak));
    }
}

/// With no Explorer window open and Quickdraw hidden, gives unused memory back to Windows
/// (on a worker thread, since compacting the heap can take a moment).
pub fn trim_idle_memory(cx: &App) {
    if explorer_windows(cx).is_empty() && !launcher::is_visible(cx) {
        std::thread::spawn(win::trim_memory);
    }
}

/// Opens a new Explorer window at `location`, optionally selecting an item.
pub fn open_window(location: Location, select: Option<PathBuf>, cx: &mut App) {
    let options = window_options(cx);
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| explorer::Explorer::new(location, select, window, cx))
    }) {
        Ok((handle, entity)) => register_explorer(handle, &entity, cx),
        Err(e) => eprintln!("failed to open window: {e}"),
    }
}

/// Opens a window at `bounds` holding a tab torn off another window.
pub fn open_window_with_tab(tab: explorer::ClosedTab, bounds: Bounds<Pixels>, cx: &mut App) {
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..window_options(cx) };
    let location = tab.location.clone();
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            let mut e = explorer::Explorer::new(location, None, window, cx);
            e.adopt_tab(tab, window, cx);
            e
        })
    }) {
        Ok((handle, entity)) => register_explorer(handle, &entity, cx),
        Err(e) => eprintln!("failed to open window: {e}"),
    }
}

/// Opens `location` in a new tab of the most recent Explorer window (brought forward), or in
/// a new window if none is open.
pub fn open_in_tab(location: Location, select: Option<PathBuf>, cx: &mut App) {
    // Reuse a tab already showing the location, in the most recent window that has one.
    let existing = explorer_windows(cx)
        .into_iter()
        .rev()
        .find_map(|(handle, entity)| entity.read(cx).tab_showing(&location).map(|ix| (handle, entity, ix)));
    if let Some((handle, entity, ix)) = existing {
        let _ = handle.update(cx, |_, window, cx| {
            window.activate_window();
            entity.update(cx, |e, cx| e.focus_tab_selecting(ix, select, window, cx));
        });
        return;
    }
    let Some((handle, entity)) = explorer_windows(cx).last().cloned() else {
        open_window(location, select, cx);
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        window.activate_window();
        entity.update(cx, |e, cx| e.open_tab_selecting(location, select, window, cx));
    });
}

/// Shows a collection (from Quickdraw) in the most recent window, or a new one at the startup
/// location: `tabs` opens all its folders in tabs, otherwise its sidebar section is shown
/// (unhidden, expanded) and scrolled into view.
pub fn show_collection(id: u64, tabs: bool, cx: &mut App) {
    if cx.global::<Prefs>().collection(id).is_none() {
        return;
    }
    let (handle, entity) = match explorer_windows(cx).last().cloned() {
        Some(t) => t,
        None => {
            let location = cx.global::<Prefs>().startup_location();
            open_window(location, None, cx);
            match explorer_windows(cx).last().cloned() {
                Some(t) => t,
                None => return,
            }
        }
    };
    let _ = handle.update(cx, |_, window, cx| {
        window.activate_window();
        entity.update(cx, |e, cx| {
            if tabs {
                e.open_collection_tabs(id, window, cx);
            } else {
                e.reveal_collection(id, cx);
            }
        });
    });
}

/// Opens a window with several tabs (restored session).
pub fn open_window_tabs(locations: Vec<Location>, active: usize, layout: Option<panes::SessionLayout>, cx: &mut App) {
    let options = window_options(cx);
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| explorer::Explorer::with_tabs(locations, active, layout, None, window, cx))
    }) {
        Ok((handle, entity)) => register_explorer(handle, &entity, cx),
        Err(e) => eprintln!("failed to open window: {e}"),
    }
}

/// Opens a window the way a plain launch does: the saved session if no window is open,
/// otherwise the startup location.
pub fn open_default_window(cx: &mut App) {
    let prefs = cx.global::<Prefs>();
    let session = if explorer_windows(cx).is_empty() { prefs.session_with_layout() } else { None };
    match session {
        Some((tabs, active, layout)) => open_window_tabs(tabs, active, layout, cx),
        None => {
            let location = prefs.startup_location();
            open_window(location, None, cx)
        }
    }
}

/// Brings the most recent Explorer window forward, opening one if there is none.
pub fn show_main_window(cx: &mut App) {
    match explorer_windows(cx).last() {
        Some((handle, _)) => {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
        None => open_default_window(cx),
    }
}

fn open_settings(cx: &mut App) {
    if explorer_windows(cx).is_empty() {
        open_window(Location::Settings, None, cx);
        return;
    }
    if let Some((handle, entity)) = explorer_windows(cx).last().cloned() {
        let _ = handle.update(cx, |_, window, cx| {
            window.activate_window();
            entity.update(cx, |e, cx| e.open_settings(window, cx));
        });
    }
}

/// Tray "Quit": asks each window that still has operations running (like closing it would),
/// then exits.
pub fn quit_app(cx: &mut App) {
    for (handle, entity) in explorer_windows(cx) {
        let ok = handle
            .update(cx, |_, window, cx| entity.update(cx, |e, cx| e.should_close(window, cx)))
            .unwrap_or(true);
        if !ok {
            // That window now asks about its operations; quit once it has closed.
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            cx.global_mut::<Resident>().quitting = true;
            return;
        }
    }
    tray::remove_icon();
    cx.quit();
}

fn on_agent_event(event: AgentEvent, cx: &mut App) {
    match event {
        AgentEvent::Open => show_main_window(cx),
        AgentEvent::Search => launcher::toggle(cx),
        AgentEvent::Settings => open_settings(cx),
        AgentEvent::Quit => quit_app(cx),
        AgentEvent::DialogJump(dialog) => jump_dialog(dialog, cx),
        AgentEvent::HotkeyRegistered(result) => {
            cx.global_mut::<Resident>().hotkey_error = result.err();
            update_tray_texts(cx);
        }
    }
}

/// Starts the tray icon and hotkey (once).
fn start_agent(cx: &mut App) {
    if tray::running() {
        return;
    }
    let (tx, rx) = async_channel::unbounded::<AgentEvent>();
    tray::start(tx, "Folio".into());
    apply_hotkey(cx);
    cx.spawn(async move |cx| {
        while let Ok(event) = rx.recv().await {
            cx.update(|cx| on_agent_event(event, cx));
        }
    })
    .detach();
}

/// Applies the "keep running in the background" and "start with Windows" settings.
pub fn apply_background_prefs(cx: &mut App) {
    let (background, autostart) = {
        let p = cx.global::<Prefs>();
        (p.run_in_background, p.start_with_windows && p.run_in_background)
    };
    let primary = cx.global::<Resident>().primary;
    cx.global_mut::<Resident>().enabled = background && primary;
    if background && primary {
        start_agent(cx);
        launcher::start(cx);
        // Built ahead of time so the first shortcut press opens it instantly.
        cx.defer(|cx| {
            launcher::ensure_window(cx);
        });
    } else {
        tray::stop();
        launcher::stop(cx);
        launcher::hide(cx);
    }
    if let Err(e) = tray::set_autostart(autostart) {
        eprintln!("folio: {e}");
    }
    tray::set_dialog_jump(cx.global::<Prefs>().dialog_jump);
}

/// Applies "Open folders in Folio" (the primary instance only, so a second copy never
/// repoints it).
pub fn apply_file_manager_pref(cx: &mut App) -> Result<(), String> {
    if !cx.global::<Resident>().primary {
        return Ok(());
    }
    tray::set_default_file_manager(cx.global::<Prefs>().default_file_manager)
}

/// The folder shown in the Explorer window used last, if it shows one.
fn current_folder(cx: &mut App) -> Option<PathBuf> {
    let windows = explorer_windows(cx);
    let hwnds: Vec<isize> = windows.iter().map(|(h, _)| h.update(cx, |_, w, _| win::native_window_id(w)).unwrap_or(0)).collect();
    let ix = filedialog::topmost_of(&hwnds).or(windows.len().checked_sub(1))?;
    match &windows[ix].1.read(cx).tab().location {
        Location::Dir(p) | Location::Search { root: p, .. } => Some(p.clone()),
        _ => None,
    }
}

/// Ctrl+G in a file dialog: show the folder open in Folio there.
fn jump_dialog(dialog: isize, cx: &mut App) {
    let Some(dir) = current_folder(cx) else {
        filedialog::beep();
        return;
    };
    std::thread::spawn(move || {
        if let Err(e) = filedialog::navigate(dialog, &dir, None) {
            eprintln!("folio: {e}");
            filedialog::beep();
        }
    });
}

/// Registers the configured hotkey with the agent (the outcome comes back as an event).
pub fn apply_hotkey(cx: &mut App) {
    match hotkey::Hotkey::parse(&cx.global::<Prefs>().hotkey) {
        Ok(k) => tray::set_hotkey(k.modifiers, k.vk),
        Err(e) => {
            tray::set_hotkey(0, 0);
            cx.global_mut::<Resident>().hotkey_error = Some(e);
        }
    }
    update_tray_texts(cx);
}

fn update_tray_texts(cx: &App) {
    let label = hotkey::Hotkey::parse(&cx.global::<Prefs>().hotkey).map(|k| k.label()).unwrap_or_default();
    let tooltip = match &cx.global::<Resident>().hotkey_error {
        None if !label.is_empty() => format!("Folio — {label} for Quickdraw"),
        _ => "Folio — Quickdraw shortcut unavailable".to_string(),
    };
    tray::set_texts(tooltip, label);
}

/// A launch handed over by another `folio.exe`.
fn on_forwarded(req: Request, cx: &mut App) {
    if req.has_flag("--search") {
        on_agent_event(AgentEvent::Search, cx);
        return;
    }
    if req.target().is_some() {
        // Checking the path touches the disk (a dead network share can take many seconds),
        // so do it off the UI thread: open windows stay responsive meanwhile.
        let probe = cx.background_executor().spawn(async move {
            let target = probe_target(&req);
            (req, target)
        });
        cx.spawn(async move |cx| {
            let (req, target) = probe.await;
            cx.update(|cx| finish_forwarded(&req, target, cx));
        })
        .detach();
        return;
    }
    finish_forwarded(&req, None, cx);
}

/// Opens what a forwarded launch asked for, once its target (if any) has been checked.
fn finish_forwarded(req: &Request, target: Option<(Location, Option<PathBuf>)>, cx: &mut App) {
    if let Some((location, select)) = target {
        open_window(location, select, cx);
        return;
    }
    if req.has_flag("--background") {
        return;
    }
    open_default_window(cx);
}

/// Undoes Windows' quoting of a drive root: `"%1"` for `C:\` becomes `"C:\"`, which reads
/// as `C:"` (the backslash escapes the quote). Quotes can't be in a path, so drop them.
fn clean_shell_arg(arg: &str) -> String {
    let arg = arg.trim_end_matches('"');
    let b = arg.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' { format!("{arg}\\") } else { arg.to_string() }
}

/// Command line: `folio [PATH]`. A folder opens in that folder; a file opens its folder
/// with the file selected. Relative paths and %VARIABLES% are resolved.
fn startup_target(req: &Request, prefs: &Prefs) -> (Location, Option<PathBuf>, bool) {
    match probe_target(req) {
        Some((location, select)) => (location, select, true),
        None => (prefs.startup_location(), None, false),
    }
}

/// The location (and item to select) the command line names, or `None` when it names
/// nothing that exists. Touches the disk, so call it off the UI thread once windows are open.
fn probe_target(req: &Request) -> Option<(Location, Option<PathBuf>)> {
    let arg = clean_shell_arg(req.target()?);
    let arg = arg.as_str();
    if let Some(server) = fs::bare_server(&fs::expand_env(arg)) {
        return Some((Location::Server(server), None));
    }
    let path = fs::resolve_input(arg, req.cwd.as_deref());
    if path.is_dir() {
        return Some((Location::Dir(path), None));
    }
    if path.is_file() {
        if let Some(parent) = path.parent() {
            return Some((Location::Dir(parent.to_path_buf()), Some(path)));
        }
    }
    eprintln!("folio: \"{arg}\" was not found; opening the default location");
    None
}

/// Debug builds get their own settings, history, index and single-instance names (all
/// follow `FOLIO_CONFIG_DIR`), so `cargo run` never talks to or changes the installed Folio.
#[cfg(debug_assertions)]
fn use_dev_identity() {
    if std::env::var_os("FOLIO_CONFIG_DIR").is_none() {
        if let Some(dir) = dirs::config_dir() {
            // SAFETY: first thing in `main`, before any other thread exists.
            unsafe { std::env::set_var("FOLIO_CONFIG_DIR", dir.join("Folio-dev")) };
        }
    }
}

fn main() {
    #[cfg(debug_assertions)]
    use_dev_identity();
    update::run_hooks();
    win::init_process();
    let req = Request::current();
    // Hand the launch to an already running Folio (unless asked to run separately).
    let listener = if req.has_flag("--standalone") {
        None
    } else {
        match instance::claim() {
            instance::Claim::Primary(listener) => Some(listener),
            instance::Claim::Secondary if instance::forward(&req) => return,
            // The other instance didn't answer: run on our own, without tray or hotkey.
            instance::Claim::Secondary => None,
        }
    };
    let prefs = Prefs::load();
    let primary = listener.is_some();
    let resident = primary && prefs.run_in_background;
    let background = req.has_flag("--background");
    if background && !resident {
        // Started with Windows, but background mode has since been turned off.
        return;
    }
    let (location, select, explicit) = startup_target(&req, &prefs);
    let session = if explicit { None } else { prefs.session_with_layout() };
    gpui_kit::application().with_assets(web::Assets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        // GPUI hides the pointer on character keys by default, which made it vanish on Space (Peek).
        cx.set_cursor_hide_mode(CursorHideMode::Never);
        let theme = prefs.theme;
        cx.set_global(prefs);
        cx.set_global(Resident { enabled: resident, primary, ..Default::default() });
        update::init(primary, cx);
        apply_theme(theme, None, cx);
        explorer::bind_keys(cx);
        launcher::bind_keys(cx);
        if let Some(listener) = listener {
            let (tx, rx) = async_channel::unbounded::<Request>();
            listener.start(move |req| {
                let _ = tx.send_blocking(req);
            });
            cx.spawn(async move |cx| {
                while let Ok(req) = rx.recv().await {
                    cx.update(|cx| on_forwarded(req, cx));
                }
            })
            .detach();
        }
        apply_background_prefs(cx);
        // Re-applied each start so the entries follow the installed exe.
        if let Err(e) = apply_file_manager_pref(cx) {
            eprintln!("folio: {e}");
        }
        if !background {
            match session {
                Some((tabs, active, layout)) => open_window_tabs(tabs, active, layout, cx),
                None => open_window(location, select, cx),
            }
        }
        cx.on_window_closed(|cx, _| {
            let r = cx.global::<Resident>();
            // Hidden, reusable windows (Peek) don't keep the app alive.
            let last = explorer_windows(cx).is_empty();
            if last && (!r.enabled || r.quitting) {
                tray::remove_icon();
                cx.quit();
            } else if last {
                // Staying in the tray: once the closed window's view (icons, previews) has
                // been released, return the memory it used.
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                    let _ = cx.update(|cx| trim_idle_memory(cx));
                })
                .detach();
            }
        })
        .detach();
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn shell_args_are_unquoted() {
        assert_eq!(clean_shell_arg(r#"C:""#), r"C:\");
        assert_eq!(clean_shell_arg(r"D:\Projects"), r"D:\Projects");
        assert_eq!(clean_shell_arg(r#"D:\Projects""#), r"D:\Projects");
        assert_eq!(clean_shell_arg("notes.txt"), "notes.txt");
    }

    #[test]
    fn probe_target_resolves_folders_files_and_missing_paths() {
        let dir = std::env::temp_dir().join(format!("folio-probe-target-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, "x").unwrap();
        let req = |p: &std::path::Path| Request { args: vec![p.display().to_string()], cwd: None };
        assert_eq!(probe_target(&req(&dir)), Some((Location::Dir(dir.clone()), None)));
        assert_eq!(probe_target(&req(&file)), Some((Location::Dir(dir.clone()), Some(file.clone()))));
        assert_eq!(probe_target(&req(&dir.join("missing"))), None);
        assert_eq!(probe_target(&Request { args: vec!["--background".into()], cwd: None }), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn off_screen_windows_are_recovered() {
        let screen = [Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)))];
        let p = |x: f32, y: f32| WindowPlacement { x, y, width: 1200., height: 780., maximized: false };
        assert!(placement_visible(&p(100., 100.), &screen));
        assert!(!placement_visible(&p(2500., 100.), &screen), "monitor unplugged");
        assert!(!placement_visible(&p(100., -400.), &screen), "title bar above the screen");
        assert!(!placement_visible(&WindowPlacement { width: 50., ..p(0., 0.) }, &screen));
    }
}
