// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod explorer;
mod fs;
mod icons;
mod media;
mod ops;
mod pdf;
mod prefs;
mod preview;
mod shell;
mod view;
mod wic;
mod win;

use std::path::PathBuf;

use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::*;

use crate::fs::Location;
use crate::prefs::{Prefs, ThemePref, WindowPlacement};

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
    let saved = cx.global::<Prefs>().window.filter(|p| cx.windows().is_empty() && placement_visible(p, &displays));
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

/// Opens a new Explorer window at `location`, optionally selecting an item.
pub fn open_window(location: Location, select: Option<PathBuf>, cx: &mut App) {
    let options = window_options(cx);
    if let Err(e) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| explorer::Explorer::new(location, select, window, cx))
    }) {
        eprintln!("failed to open window: {e}");
    }
}

/// Opens a window with several tabs (restored session).
pub fn open_window_tabs(locations: Vec<Location>, active: usize, cx: &mut App) {
    let options = window_options(cx);
    if let Err(e) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| explorer::Explorer::with_tabs(locations, active, None, window, cx))
    }) {
        eprintln!("failed to open window: {e}");
    }
}

/// Command line: `ferrule [PATH]`. A folder opens in that folder; a file opens its folder
/// with the file selected. Relative paths and %VARIABLES% are resolved.
fn startup_target(prefs: &Prefs) -> (Location, Option<PathBuf>, bool) {
    let arg = std::env::args().skip(1).find(|a| !a.starts_with("--"));
    if let Some(arg) = arg {
        if let Some(server) = fs::bare_server(&fs::expand_env(&arg)) {
            return (Location::Server(server), None, true);
        }
        let cwd = std::env::current_dir().ok();
        let path = fs::resolve_input(&arg, cwd.as_deref());
        if path.is_dir() {
            return (Location::Dir(path), None, true);
        }
        if path.is_file() {
            if let Some(parent) = path.parent() {
                return (Location::Dir(parent.to_path_buf()), Some(path), true);
            }
        }
        eprintln!("ferrule: \"{arg}\" was not found; opening the default location");
    }
    (prefs.startup_location(), None, false)
}

fn main() {
    win::init_process();
    let prefs = Prefs::load();
    let (location, select, explicit) = startup_target(&prefs);
    let session = if explicit { None } else { prefs.session() };
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        // GPUI hides the pointer on character keys by default, which made it vanish on Space (Peek).
        cx.set_cursor_hide_mode(CursorHideMode::Never);
        let theme = prefs.theme;
        cx.set_global(prefs);
        apply_theme(theme, None, cx);
        explorer::bind_keys(cx);
        match session {
            Some((tabs, active)) => open_window_tabs(tabs, active, cx),
            None => open_window(location, select, cx),
        }
        cx.on_window_closed(|cx, _| {
            // A hidden, reusable Peek window doesn't keep the app alive.
            if cx.windows().iter().all(|w| w.downcast::<view::PeekWindow>().is_some()) {
                cx.quit();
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
    fn off_screen_windows_are_recovered() {
        let screen = [Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)))];
        let p = |x: f32, y: f32| WindowPlacement { x, y, width: 1200., height: 780., maximized: false };
        assert!(placement_visible(&p(100., 100.), &screen));
        assert!(!placement_visible(&p(2500., 100.), &screen), "monitor unplugged");
        assert!(!placement_visible(&p(100., -400.), &screen), "title bar above the screen");
        assert!(!placement_visible(&WindowPlacement { width: 50., ..p(0., 0.) }, &screen));
    }
}
