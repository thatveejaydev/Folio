//! Rendering for the Explorer window.

use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, FocusableExt as _, Icon, IconName, Sizable, TITLE_BAR_HEIGHT, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::explorer::MenuItem;
use crate::explorer::*;
use crate::fs::{self, Entry, Location, SortKey};
use crate::icons::{self, Source};
use crate::media;
use crate::preview;
use crate::ops::{Outcome, Resolution};
use crate::prefs::{Prefs, ViewMode};
use crate::shell::{Special, Stock};
use crate::win;

fn icon(path: &'static str) -> Icon {
    Icon::new(IconName::File).path(path)
}

const SIDEBAR_ROW_HEIGHT: f32 = 26.;
const SIDEBAR_ROW_GAP: f32 = 6.;
const SIDEBAR_PADDING: f32 = 8.;
const PANE_TAB_HEIGHT: Pixels = px(36.);

fn explorer_text_size(cx: &App) -> Rems {
    rems(cx.global::<Prefs>().text_size.rem_scale())
}

fn sidebar_chevron(path: &'static str, color: Hsla) -> Div {
    h_flex().w(px(16.)).flex_shrink_0().justify_center().child(icon(path).xsmall().text_color(color))
}

/// The accent chosen in Settings › Appearance (lighter on dark themes).
pub(crate) fn accent_color(cx: &App) -> Hsla {
    win_accent(cx).0
}

/// The accent chosen in Settings › Appearance and the text drawn on it.
pub(crate) fn win_accent(cx: &App) -> (Hsla, Hsla) {
    let dark = cx.theme().mode.is_dark();
    let accent = cx.try_global::<Prefs>().map(|p| p.accent).unwrap_or_default();
    (rgb(accent.rgb(dark)).into(), rgb(if dark { 0x000000 } else { 0xffffff }).into())
}

/// The details pane's "Quickdraw: Not indexed (…)" row, when Quickdraw is on and skips `path`.
fn quickdraw_row(path: &Path, is_dir: bool, drives: &[fs::DriveInfo], cx: &App) -> Option<(String, String)> {
    let p = cx.global::<Prefs>();
    if !p.run_in_background || (p.index_drives.is_none() && drives.is_empty()) {
        return None;
    }
    let why = crate::index::not_indexed(p, path, is_dir, |root| drives.iter().any(|d| d.kind == fs::DriveKind::Fixed && fs::same_path_lexical(&d.root, root)))?;
    Some(("Quickdraw".into(), format!("Not indexed ({})", why.describe())))
}

/// A thin accent bar between tabs marking where a dragged-in tab will be inserted.
/// It is absolutely positioned on a tab's edge, so showing it never shifts the tabs (which
/// would move the drop midpoints under the pointer and make the marker flicker).
/// `idle`: dropping there wouldn't move the tab, so the bar is grey instead of the accent.
fn tab_drop_marker(at_end: bool, idle: bool, cx: &App) -> AnyElement {
    let bar = div().absolute().top(px(3.)).bottom(px(3.)).w(px(3.)).rounded_full().bg(tab_marker_color(idle, cx));
    if at_end { bar.right_0() } else { bar.left_0() }.into_any_element()
}

/// A horizontal line between sidebar collections marking where a dragged one will land.
/// Absolutely positioned (`top` from its parent's top edge) so it never shifts the rows.
fn collection_drop_line(top: Pixels, idle: bool, cx: &App) -> AnyElement {
    div().absolute().left_1().right_1().top(top).h(px(2.)).rounded_full().bg(tab_marker_color(idle, cx)).into_any_element()
}

/// The tab drop marker's colour: the accent, or grey where a drop wouldn't move the tab.
fn tab_marker_color(idle: bool, cx: &App) -> Hsla {
    if idle { cx.theme().muted_foreground.opacity(0.6) } else { accent_color(cx) }
}

/// A text box the Windows 11 way: no focus ring, a 2px accent line along its bottom edge
/// while it has focus.
pub(crate) fn fluent_box(input: Input, focused: bool, cx: &App) -> Div {
    let (accent, radius) = (accent_color(cx), cx.theme().radius);
    div().relative().w_full().child(input.focus_ring(false)).when(focused, |d| {
        d.child(div().absolute().left(px(1.)).right(px(1.)).bottom_0().h(px(2.)).rounded_b(radius).bg(accent))
    })
}

impl Explorer {
    /// [`fluent_box`] for an input whose focus is tracked by `state`.
    pub(crate) fn fluent_input(&self, input: Input, state: &Entity<InputState>, window: &Window, cx: &App) -> Div {
        let focused = state.read(cx).focus_handle(cx).is_focused(window);
        fluent_box(input, focused, cx)
    }
}

pub(crate) fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| {
        // Never over an open menu or dialog: the control under it isn't what the user is looking at.
        if overlay_open(window, cx) {
            return cx.new(|_| EmptyView).into();
        }
        Tooltip::new(text.clone()).build(window, cx)
    }
}

/// A tooltip for a control inside a dialog (shown while the dialog is open).
fn dialog_tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

/// Windows with a menu or dialog open (tooltips stay hidden there).
#[derive(Default)]
struct OverlayWindows(std::collections::HashSet<WindowId>);

impl Global for OverlayWindows {}

fn overlay_open(window: &Window, cx: &App) -> bool {
    cx.try_global::<OverlayWindows>().is_some_and(|o| o.0.contains(&window.window_handle().window_id()))
}

fn set_overlay_open(window: &Window, open: bool, cx: &mut App) {
    let id = window.window_handle().window_id();
    if open != overlay_open(window, cx) {
        let set = &mut cx.default_global::<OverlayWindows>().0;
        if open {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }
}

/// Shortens `text` to about `max` characters by cutting out its middle, at a path separator
/// where it can, so a path keeps its drive and its last folders.
fn middle_ellipsis(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max || max < 8 {
        return text.to_string();
    }
    let keep = max - 1;
    let mut head = keep * 2 / 5;
    let mut tail = keep - head;
    // Prefer to cut just after a separator in the head and just before one in the tail.
    if let Some(i) = chars[..head].iter().rposition(|c| matches!(c, '\\' | '/')) {
        if i + 1 >= head / 2 {
            tail += head - (i + 1);
            head = i + 1;
        }
    }
    let start = chars.len() - tail;
    if let Some(j) = chars[start..].iter().position(|c| matches!(c, '\\' | '/')) {
        if j < tail / 2 {
            tail -= j;
        }
    }
    let start = chars.len() - tail;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[start..]);
    out
}

/// "2 done, 1 failed, 1 skipped" for a list of per-item results (empty when there are none).
fn outcome_summary(results: &[crate::ops::ItemResult]) -> String {
    let count = |f: fn(&Outcome) -> bool| results.iter().filter(|r| f(&r.outcome)).count();
    let parts = [
        (count(|o| matches!(o, Outcome::Done)), "done"),
        (count(|o| matches!(o, Outcome::Partial(_))), "partly done"),
        (count(|o| matches!(o, Outcome::Failed(_))), "failed"),
        (count(|o| matches!(o, Outcome::Skipped(_))), "skipped"),
        (count(|o| matches!(o, Outcome::Cancelled)), "cancelled"),
    ];
    parts.iter().filter(|(n, _)| *n > 0).map(|(n, w)| format!("{n} {w}")).collect::<Vec<_>>().join(", ")
}

/// "1.2 MB (1,234,567 bytes)", or just "29 bytes" when the exact count adds nothing.
fn size_with_bytes(bytes: u64) -> String {
    fs::size_with_bytes(bytes)
}

/// " · ~4 s left" from the progress so far (empty until there's enough to go on).
fn time_left(started: std::time::SystemTime, done: u64, total: u64) -> String {
    let Ok(elapsed) = started.elapsed() else { return String::new() };
    let secs = elapsed.as_secs_f64();
    if secs < 1.5 || done == 0 || done >= total {
        return String::new();
    }
    let left = (total - done) as f64 / (done as f64 / secs);
    let text = match left as u64 {
        0..=59 => format!("~{} s", left.ceil().max(1.) as u64),
        60..=3599 => format!("~{} min", (left / 60.).round() as u64),
        n => format!("~{} h {} min", n / 3600, (n % 3600) / 60),
    };
    format!(" · {text} left")
}

/// A 12 px progress ring (the minimized operations chip): a track and an arc from the top.
fn progress_ring(fraction: f32, track: Hsla, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |b, _, window, _| {
            let center = b.center();
            let r = px(4.5);
            let mut arc = |from: f32, to: f32, color: Hsla| {
                if to <= from {
                    return;
                }
                let steps = ((to - from) * 48.).ceil().max(2.) as usize;
                let points: Vec<Point<Pixels>> = (0..=steps)
                    .map(|i| {
                        let a = (from + (to - from) * i as f32 / steps as f32) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
                        point(center.x + r * a.cos(), center.y + r * a.sin())
                    })
                    .collect();
                let mut path = PathBuilder::stroke(px(1.6));
                path.add_polygon(&points, false);
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            };
            arc(0., 1., track);
            arc(0., fraction.clamp(0., 1.), color);
        },
    )
    .size(px(12.))
    .flex_shrink_0()
}

/// "UTF-8 · 1,234 lines · beginning of the file" under a text preview.
fn text_note(doc: &preview::TextDoc) -> String {
    let mut note = format!("{} · {} line{}", doc.encoding.label(), doc.line_count(), if doc.line_count() == 1 { "" } else { "s" });
    if doc.loading_more {
        note.push_str(" · loading more…");
    } else if doc.truncated {
        note.push_str(" · beginning of the file");
    }
    note
}

/// A light/grey checkerboard under the part of `shown` (at `offset` in the element) that is
/// visible, so transparent pixels read as transparent. Squares are drawn only where needed.
fn checkerboard(offset: (f32, f32), shown: (f32, f32)) -> impl IntoElement {
    canvas(|_, _, _| {}, move |bounds, _, window, _| {
        let image = Bounds::new(bounds.origin + point(px(offset.0), px(offset.1)), size(px(shown.0), px(shown.1)));
        let visible = bounds.intersect(&image);
        paint_checker(window, visible, Corners::default());
    })
    .absolute()
    .inset_0()
}

/// Paints the checkerboard over `visible`, rounding the corners given in `radii`: a grey
/// quad under GPUI's checkerboard pattern of white squares (two quads, whatever the size).
fn paint_checker(window: &mut Window, visible: Bounds<Pixels>, radii: Corners<Pixels>) {
    const CELL: f32 = 12.;
    if visible.size.width <= px(0.) || visible.size.height <= px(0.) {
        return;
    }
    // The pattern is laid out in device pixels from the quad's origin.
    let cell = CELL * window.scale_factor();
    window.paint_quad(fill(visible, rgb(0xd9d9d9)).corner_radii(radii));
    window.paint_quad(fill(visible, gpui_kit::checkerboard(rgb(0xffffff), cell)).corner_radii(radii));
}

/// Where Peek's image goes: fitted to the element, or at a zoomed size and pan offset.
#[derive(Clone, Copy)]
enum PeekPlacement {
    Fit { natural: (f32, f32) },
    At { offset: (f32, f32), shown: (f32, f32) },
}

/// Peek's image at its placement in the element, painted directly so its visible part can
/// take Peek's rounded corners: GPUI clips children to a rectangle, so an image reaching a
/// window corner would otherwise square it off. Animated images advance from `epoch`.
fn peek_image_canvas(
    image: std::sync::Arc<RenderImage>, placement: PeekPlacement, alpha: bool, radius: f32,
    epoch: std::rc::Rc<AnimClock>,
) -> impl IntoElement {
    canvas(|_, _, _| {}, move |area, _, window, cx| {
        // Fit is resolved against this frame's bounds, not last frame's measurement, so a
        // freshly opened or resized Peek never paints the image smaller than the window.
        let (offset, shown) = match placement {
            PeekPlacement::At { offset, shown } => (offset, shown),
            PeekPlacement::Fit { natural } => {
                let size = (f32::from(area.size.width), f32::from(area.size.height));
                let zoom = preview::zoom::fit(natural, size);
                let shown = (natural.0 * zoom, natural.1 * zoom);
                // Centred, including when a sliver-gap fill crops a pixel or two.
                let centre = ((size.0 - shown.0) / 2., (size.1 - shown.1) / 2.);
                (preview::zoom::clamp(centre, shown, size), shown)
            }
        };
        let image_bounds = Bounds::new(area.origin + point(px(offset.0), px(offset.1)), size(px(shown.0), px(shown.1)));
        let visible = area.intersect(&image_bounds);
        if visible.size.width <= px(0.) || visible.size.height <= px(0.) {
            return;
        }
        // Only corners within Peek's own rounded corners are rounded (not a letterboxed
        // image's corners well inside the window).
        let near = |a: Pixels, b: Pixels| (a - b).abs() < px(radius);
        let round = |x: bool, y: bool| if x && y { px(radius) } else { px(0.) };
        let (l, t) = (near(visible.left(), area.left()), near(visible.top(), area.top()));
        let (r, b) = (near(visible.right(), area.right()), near(visible.bottom(), area.bottom()));
        let radii = Corners { top_left: round(l, t), top_right: round(r, t), bottom_right: round(r, b), bottom_left: round(l, b) };
        if alpha {
            paint_checker(window, visible, radii);
        }
        let (frame, wait) = peek_image_frame(&image, &epoch);
        if let Some(wait) = wait {
            schedule_next_frame(image.id, frame, wait, &epoch, window, cx);
        }
        let _ = window.paint_image(area, image_bounds, radii, image, frame, false);
    })
    .absolute()
    .inset_0()
}

/// Playback state of Peek's animated image: when it started, its frame delays (read once
/// per image, not every frame) and the frame a repaint timer is already waiting to replace.
#[derive(Default)]
pub struct AnimClock {
    epoch: std::cell::Cell<Option<(ImageId, std::time::Instant)>>,
    delays: std::cell::RefCell<Option<(ImageId, Vec<std::time::Duration>)>>,
    /// The frame a timer will replace, and when it's due (a timer long overdue was lost).
    pending: std::cell::Cell<Option<((ImageId, usize), std::time::Instant)>>,
}

/// The frame of an animated image to show now, looping from when this image first painted,
/// and how long until the next one (`None` for a still image).
fn peek_image_frame(image: &RenderImage, clock: &AnimClock) -> (usize, Option<std::time::Duration>) {
    let count = image.frame_count();
    if count <= 1 {
        return (0, None);
    }
    let start = match clock.epoch.get() {
        Some((id, start)) if id == image.id => start,
        _ => {
            let now = std::time::Instant::now();
            clock.epoch.set(Some((image.id, now)));
            now
        }
    };
    let mut delays = clock.delays.borrow_mut();
    if delays.as_ref().is_none_or(|(id, d)| *id != image.id || d.len() != count) {
        let list = (0..count).map(|i| std::time::Duration::from(image.delay(i)).max(std::time::Duration::from_millis(20))).collect();
        *delays = Some((image.id, list));
    }
    let (_, list) = delays.as_ref().expect("set above");
    let (frame, wait) = frame_at(list, start.elapsed());
    (frame, Some(wait))
}

/// Which of the looping frames with these `delays` shows `elapsed` after the start, and
/// how long it has left on screen.
fn frame_at(delays: &[std::time::Duration], elapsed: std::time::Duration) -> (usize, std::time::Duration) {
    let total: std::time::Duration = delays.iter().sum();
    if total.is_zero() {
        return (0, std::time::Duration::from_millis(20));
    }
    let mut at = std::time::Duration::from_nanos((elapsed.as_nanos() % total.as_nanos()) as u64);
    for (i, delay) in delays.iter().enumerate() {
        if at < *delay {
            return (i, *delay - at);
        }
        at -= *delay;
    }
    (0, delays[0])
}

/// Repaints the view being painted when the shown frame's time is up (one timer per frame,
/// however often it repaints meanwhile; a timer for a replaced image does nothing).
fn schedule_next_frame(image: ImageId, frame: usize, wait: std::time::Duration, clock: &std::rc::Rc<AnimClock>, window: &mut Window, cx: &mut App) {
    let key = (image, frame);
    let now = std::time::Instant::now();
    if clock.pending.get().is_some_and(|(k, due)| k == key && now < due + std::time::Duration::from_millis(250)) {
        return;
    }
    clock.pending.set(Some((key, now + wait)));
    let view = window.current_view();
    let clock = clock.clone();
    window
        .spawn(cx, async move |cx| {
            cx.background_executor().timer(wait).await;
            let _ = cx.update(|_, cx| {
                if clock.pending.get().is_some_and(|(k, _)| k == key) {
                    clock.pending.set(None);
                    cx.notify(view);
                }
            });
        })
        .detach();
}

fn fit_peek_visual(viewport: Size<Pixels>, width: f32, height: f32, video: bool) -> Size<Pixels> {
    let max_width = (f32::from(viewport.width) * 0.92).max(1.);
    let max_height = (f32::from(viewport.height) * 0.88).max(1.);
    let min_width: f32 = if video { 360. } else { 280. };
    let min_height: f32 = if video { 240. } else { 160. };
    let scale = 1_f32.max(min_width / width).max(min_height / height)
        .min(max_width / width).min(max_height / height);
    size(px((width * scale).max(min_width).min(max_width)), px((height * scale).max(min_height).min(max_height)))
}

/// Peek's outer size for content of `inner` size, so the content area inside the border keeps
/// the media's shape (no hairline gap beside it).
fn with_peek_border(inner: Size<Pixels>, viewport: Size<Pixels>) -> Size<Pixels> {
    let border = px(2. * PEEK_BORDER);
    size(inner.width + border, inner.height + border).min(&viewport)
}

/// A tab being dragged to a new position.
#[derive(Clone)]
pub struct DraggedTab {
    /// The tab's id (indices shift as tabs close).
    pub id: u64,
    pub title: String,
}

/// A collection item being dragged: to a new position, or into another collection (Ctrl copies).
#[derive(Clone)]
pub struct DraggedPin {
    pub ix: usize,
    pub title: String,
    pub collection: u64,
    pub path: PathBuf,
}

/// A collection heading being dragged to reorder the collections.
#[derive(Clone)]
pub struct DraggedCollection {
    pub id: u64,
    pub name: String,
}

/// A sidebar tree / drive folder being dragged (only collection headings accept it).
#[derive(Clone)]
pub struct DraggedFolder {
    pub path: PathBuf,
    pub title: String,
}

fn location_source(l: &Location) -> Option<Source> {
    match l {
        Location::Dir(p) => Some(icons::folder_source(p)),
        Location::ThisPc => Some(Source::Special(Special::ThisPc)),
        Location::RecycleBin => Some(Source::Special(Special::RecycleBin)),
        Location::Server(_) => Some(Source::Stock(Stock::Server)),
        Location::Search { .. } | Location::Settings => None,
    }
}

fn location_fallback(l: &Location) -> &'static str {
    match l {
        Location::ThisPc => "icons/monitor.svg",
        Location::RecycleBin => "icons/trash.svg",
        Location::Server(_) => "icons/server.svg",
        Location::Search { .. } => "icons/search.svg",
        Location::Settings => "icons/settings.svg",
        Location::Dir(p) => fs::pin_icon(p),
    }
}

impl Explorer {
    /// A full-color Windows shell icon at `size` logical pixels (sharp at the window's
    /// DPI), or a generic outline icon until it has been loaded.
    pub fn native(&self, source: Option<Source>, size: f32, fallback: &'static str, muted: Hsla) -> AnyElement {
        let dev = icons::bucket(size * self.scale.get());
        if let Some(src) = source {
            if let Some(image) = self.icons.borrow_mut().get(src, dev) {
                return img(image).w(px(size)).h(px(size)).flex_shrink_0().into_any_element();
            }
        }
        div()
            .w(px(size))
            .h(px(size))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon(fallback).w(px(size.min(20.))).h(px(size.min(20.))).text_color(muted))
            .into_any_element()
    }

    /// A thumbnail when one exists (larger views), else the item's icon.
    fn entry_image(&self, e: &Entry, size: f32, thumbs: bool, muted: Hsla) -> AnyElement {
        if thumbs && size >= 48. {
            if let Some(src) = icons::thumb_source(e) {
                let dev = icons::bucket(size * self.scale.get());
                let failed = self.icons.borrow().failed(&src, dev);
                if !failed {
                    if let Some(image) = self.icons.borrow_mut().get(src, dev) {
                        return img(image).w(px(size)).h(px(size)).flex_shrink_0().into_any_element();
                    }
                }
            }
        }
        let el = self.native(Some(icons::icon_source(e)), size, fs::icon_for(e), muted);
        // Shortcut overlay arrow when the shell gave us a plain type icon.
        if icons::is_shortcut(&e.name) {
            return div()
                .relative()
                .flex_shrink_0()
                .child(el)
                .child(div().absolute().left_0().bottom_0().child(self.native(Some(Source::Stock(Stock::Link)), (size / 2.).max(10.), "icons/arrow-up-right.svg", muted)))
                .into_any_element();
        }
        el
    }

    /// A focusable, labelled button with a visible keyboard focus ring, and its label as a tooltip.
    fn button(
        &self,
        id: impl Into<ElementId>,
        icon_path: Option<&'static str>,
        label: Option<&str>,
        a11y: &str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        self.plain_button(id, icon_path, label, a11y, enabled, cx, on_click).tooltip(tip(a11y.to_string()))
    }

    /// [`Self::button`] without a tooltip (used in the sidebar).
    fn plain_button(
        &self,
        id: impl Into<ElementId>,
        icon_path: Option<&'static str>,
        label: Option<&str>,
        a11y: &str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, ring) = (theme.list_hover, theme.ring);
        h_flex()
            .id(id.into())
            .focusable()
            // Tab moves within the focused pane only (Ctrl+F6 switches panes).
            .tab_stop(enabled && !self.drawing_unfocused)
            .role(Role::Button)
            .aria_label(SharedString::from(a11y.to_string()))
            .h(px(30.))
            .px(px(if label.is_some() { 8. } else { 7. }))
            .gap_1p5()
            .flex_shrink_0()
            .rounded_md()
            .text_sm()
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(ring))
            .when(enabled, |d| d.cursor_pointer().hover(move |d| d.bg(hover)))
            .when(!enabled, |d| d.opacity(0.35))
            .when_some(icon_path, |d, p| d.child(icon(p).small()))
            .when_some(label, |d, l| d.child(l.to_string()))
            .on_click(cx.listener(move |this, ev, window, cx| {
                if enabled {
                    on_click(this, ev, window, cx)
                }
            }))
    }

    /// Makes an element accept dropped items (from Folio or other apps) into `dest`.
    /// `receiver`: the tab the target belongs to, which selects what arrives if it shows
    /// `dest` (captured now: drops on another pane fire outside `in_pane`); `None` (sidebar)
    /// means the focused tab at the drop.
    fn drop_target(&self, el: Stateful<Div>, dest: PathBuf, receiver: Option<u64>, cx: &mut Context<Self>) -> Stateful<Div> {
        self.drop_target_styled(el, dest, true, receiver, cx)
    }

    fn drop_target_styled(&self, el: Stateful<Div>, dest: PathBuf, highlight: bool, receiver: Option<u64>, cx: &mut Context<Self>) -> Stateful<Div> {
        let (drop_bg, ring) = (cx.theme().drop_target, cx.theme().ring);
        let (d1, d2, d3, d4) = (dest.clone(), dest.clone(), dest.clone(), dest);
        let el = if highlight {
            el.drag_over::<DraggedItems>(move |s, _, _, _| s.bg(drop_bg).border_color(ring))
                .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(drop_bg).border_color(ring))
        } else {
            el
        };
        el.on_drag_move::<DraggedItems>(cx.listener(move |this, ev: &DragMoveEvent<DraggedItems>, _, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let paths = ev.drag(cx).paths.borrow().clone();
                this.hover_drop(&paths, &d1, ev.event.position, false);
            }
        }))
        .on_drag_move::<ExternalPaths>(cx.listener(move |this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let paths = ev.drag(cx).paths().to_vec();
                this.hover_drop(&paths, &d2, ev.event.position, true);
            }
        }))
        .on_drop(cx.listener(move |this, d: &DraggedItems, _, cx| {
            let tab = receiver.unwrap_or(this.tab().id);
            this.drop_on(d.paths.borrow().to_vec(), d3.clone(), false, tab, cx)
        }))
        .on_drop(cx.listener(move |this, p: &ExternalPaths, _, cx| {
            let tab = receiver.unwrap_or(this.tab().id);
            this.drop_on(p.paths().to_vec(), d4.clone(), true, tab, cx)
        }))
    }

    // ---- title bar & tabs -------------------------------------------------------------------

    /// Pane `pane`'s tab strip: in the title bar when it's the only pane (`title_bar`), else
    /// at the top of the pane with its maximize and ⋯ buttons.
    fn render_tab_strip(&self, pane: u64, title_bar: bool, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (active_bg, hover_bg, fg, muted, ring) =
            (theme.tab_active, theme.list_hover, theme.foreground, theme.muted_foreground, theme.ring);
        let ixs = self.pane_tab_ixs(pane);
        let shown = self.layout.pane(pane).map_or(0, |p| p.active);
        let count = ixs.len();
        let marker = self.tab_marker_at(pane, cx);
        let dragging = self.tab_drag.filter(|_| cx.has_active_drag());
        let focused = pane == self.layout.focused;

        let strip = h_flex()
            .id("tab-strip")
            .role(Role::TabList)
            .aria_label("Tabs")
            .h_full()
            .items_end()
            .gap_1()
            .min_w_0()
            .flex_shrink(1.)
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .children(ixs.iter().enumerate().map(|(pos, &ix)| {
                let tab = &self.tabs[ix];
                let is_active = tab.id == shown;
                let title = tab.location.title();
                let tab_icon: AnyElement = if tab.show_loading() {
                    icon("icons/loader-circle.svg").small().flex_shrink_0().into_any_element()
                } else {
                    self.native(location_source(&tab.location), 16., location_fallback(&tab.location), muted)
                };
                let drag = DraggedTab { id: tab.id, title: title.clone() };
                let el = h_flex()
                    .id(("tab", ix))
                    .focusable()
                    .tab_stop(!self.drawing_unfocused)
                    .role(Role::Tab)
                    .aria_selected(is_active)
                    .aria_label(SharedString::from(format!("{title}, tab {} of {count}", pos + 1)))
                    .aria_position_in_set(pos + 1)
                    .aria_size_of_set(count)
                    .h(px(30.))
                    // Fixed width like Explorer; tabs shrink evenly only when the strip runs out
                    // of room, and the strip scrolls once they hit the minimum.
                    .w(px(240.))
                    .min_w(px(90.))
                    .flex_shrink(1.)
                    .px_2()
                    .gap_2()
                    .rounded_t(px(6.))
                    .text_sm()
                    // No bottom border, so the active tab runs straight into the address row.
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(transparent_black())
                    .focus_visible(move |s| s.border_color(ring))
                    .text_color(if is_active && (focused || title_bar) { fg } else { muted })
                    .when(is_active, |d| d.bg(active_bg))
                    .when(!is_active, |d| d.hover(move |d| d.bg(hover_bg)))
                    // The tab being dragged is dimmed, so it's clear which one is moving.
                    .when(dragging == Some(tab.id), |d| d.opacity(0.5))
                    // Stop the title bar from treating clicks on a tab as a window drag.
                    // Occlude the title bar's drag region below; otherwise Windows treats the
                    // press as a caption click and swallows the release, so clicks never fire.
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _, window, cx| this.close_tab_at(ix, window, cx)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let items = this.tab_menu(ix);
                            this.open_menu("Tab", ev.position, items, window, cx);
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.activate_tab(ix, window, cx)))
                    .on_drag(drag, |d: &DraggedTab, offset, _, cx: &mut App| cx.new(|_| DragChip { right_of: None, below: true, offset, text: format!("Move tab “{}”", d.title) }))
                    .child(tab_icon)
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .child(
                        div()
                            .id(("close-tab", ix))
                            .role(Role::Button)
                            .aria_label("Close tab")
                            .flex_shrink_0()
                            .rounded_sm()
                            .p(px(2.))
                            .hover(move |d| d.bg(hover_bg))
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_at(ix, window, cx);
                            }))
                            .child(icon("icons/x.svg").xsmall()),
                    )
                    // Insertion marker on this tab's left edge (or right edge, for the last tab
                    // when the drop goes at the end) for a tab being moved here or arriving from
                    // another window.
                    .relative()
                    .when_some(marker.filter(|(at, _)| *at == pos), |d, (_, idle)| d.child(tab_drop_marker(false, idle, cx)))
                    .when_some(marker.filter(|(at, _)| *at == count && pos + 1 == count), |d, (_, idle)| d.child(tab_drop_marker(true, idle, cx)));
                let tab_el = match tab.location.dir() {
                    // A drop on a tab selects the arrivals in that tab (shown or not).
                    Some(d) => self.drop_target(el, d.to_path_buf(), Some(tab.id), cx).into_any_element(),
                    None => el.into_any_element(),
                };
                tab_el
            }));

        let geom = self.pane_geom.clone();
        let strip = div().relative().flex_shrink(1.).min_w_0().h_full().flex().items_end().child(strip).child(
            canvas(move |b, _, _| geom.borrow_mut().entry(pane).or_default().strip = b, |_, _, _, _| {}).absolute().size_full(),
        );
        let bar = if title_bar {
            h_flex()
                .id(("pane-strip", pane as usize))
                // The title bar's container doesn't shrink below its content's min width, so a zero
                // preferred width keeps the tabs from pushing it out of the window; flex_1 then
                // grows this to the space actually available, and the tabs shrink to fit.
                .w_0()
                .flex_1()
                // Keep a strip of bare title bar before the window controls to grab and drag.
                .pr(px(48.))
                .h_full()
        } else {
            h_flex().id(("pane-strip", pane as usize)).w_full().flex_shrink_0().h(PANE_TAB_HEIGHT).pt(px(4.)).px_1().bg(cx.theme().title_bar)
        };
        bar.relative()
            .min_w_0()
            .items_end()
            .gap_1()
            .child(strip)
            .when_some(marker, |d, (_, idle)| {
                // A tab is being dropped into the strip: underline it (grey where it wouldn't move).
                d.child(div().absolute().left_0().right_0().bottom_0().h(px(2.)).bg(tab_marker_color(idle, cx)))
            })
            .child(
                self.button("new-tab", Some("icons/plus.svg"), None, "New tab (Ctrl+T)", true, cx, |this, _, w, cx| this.new_tab(&NewTab, w, cx))
                    .occlude()
                    .mb(px(1.))
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default()),
            )
            .child(
                self.button("all-tabs", Some("icons/chevron-down.svg"), None, "All tabs", true, cx, |this, ev, w, cx| {
                    let items = this.tabs_menu();
                    this.open_menu("Tabs", ev.position(), items, w, cx);
                })
                .occlude()
                .mb(px(1.))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default()),
            )
            .when(title_bar, |d| d.child(self.layout_button(cx)))
            .when(!title_bar, |d| {
                let maximized = self.layout.maximized == Some(pane);
                d.child(div().flex_1())
                    .child(
                        self.button(
                            "pane-max",
                            Some(if maximized { "icons/minimize-2.svg" } else { "icons/maximize-2.svg" }),
                            None,
                            if maximized { "Restore panes (Ctrl+Shift+M)" } else { "Maximize pane (Ctrl+Shift+M)" },
                            true,
                            cx,
                            move |this, _, w, cx| this.toggle_maximize(pane, w, cx),
                        )
                        .occlude()
                        .mb(px(1.))
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default()),
                    )
                    .child(
                        self.button("pane-menu", Some("icons/ellipsis.svg"), None, "Pane options (Alt+Shift+M)", true, cx, move |this, ev, w, cx| {
                            let items = this.pane_menu(pane);
                            this.open_menu("Pane", ev.position(), items, w, cx);
                        })
                        .occlude()
                        .mb(px(1.))
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default()),
                    )
            })
            // Windows hit-tests the top ~8px of a restored window as the resize edge, which
            // overlaps the tabs. A press there starts the OS resize loop, which swallows the
            // release, so the tab under it would pick up the press and start a drag on the next
            // mouse move. An empty occluding strip keeps those presses away from the tabs.
            .when(title_bar && !window.is_maximized(), |d| d.child(div().absolute().top_0().left_0().right_0().h(px(9.)).occlude()))
    }

    /// The title bar's pane layout button (Single / Side by side / Four panes).
    fn layout_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let icon_path = match self.layout.count() {
            1 => "icons/square.svg",
            2 => "icons/columns-2.svg",
            _ => "icons/grid-2x2.svg",
        };
        self.button("pane-layout", Some(icon_path), None, "Pane layout", true, cx, |this, ev, w, cx| {
            let items = this.layout_items();
            this.open_menu("Pane layout", ev.position(), items, w, cx);
        })
        .occlude()
        .mb(px(1.))
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
    }

    // ---- toolbar ------------------------------------------------------------------------------

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        // Only the focused pane has the live address / filter boxes; others show their text.
        let live = !self.drawing_unfocused;
        let editing_path = self.editing_path && live;
        let tab = self.tab();
        let (can_back, can_fwd, can_up) = (!tab.back.is_empty(), !tab.forward.is_empty(), tab.location.parent().is_some());
        let theme = cx.theme();
        let (border, muted, hover, input_bg, popover, active) =
            (theme.border, theme.muted_foreground, theme.list_hover, theme.secondary, theme.popover, theme.list_active);

        let address: AnyElement = if editing_path {
            div().key_context("PathBar").flex_1().child(Input::new(&self.path_input).appearance(false)).into_any_element()
        } else {
            // No "This PC" root: the path starts at the drive (or share), like the location icon shows.
            let mut crumbs: Vec<(String, Location)> = Vec::new();
            match &tab.location {
                Location::Dir(path) | Location::Search { root: path, .. } => {
                    if let Some(server) = fs::unc_server(path) {
                        crumbs.push((server.clone(), Location::Server(server)));
                    }
                    let mut ancestors: Vec<&Path> = path.ancestors().collect();
                    ancestors.reverse();
                    for p in ancestors {
                        let label = match p.file_name() {
                            Some(n) => n.to_string_lossy().into_owned(),
                            None => fs::drive_label(p),
                        };
                        crumbs.push((label, Location::Dir(p.to_path_buf())));
                    }
                    if let Location::Search { query, .. } = &tab.location {
                        crumbs.push((format!("Search “{query}”"), tab.location.clone()));
                    }
                }
                Location::Server(s) => crumbs.push((s.clone(), Location::Server(s.clone()))),
                Location::RecycleBin => crumbs = vec![("Recycle Bin".into(), Location::RecycleBin)],
                Location::Settings => crumbs = vec![("Settings".into(), Location::Settings)],
                Location::ThisPc => crumbs.push(("This PC".into(), Location::ThisPc)),
            }
            let last = crumbs.len() - 1;
            let crumb_scroll = ScrollHandle::new();
            crumb_scroll.scroll_to_item(last * 2);
            let mut row = h_flex()
                .id("breadcrumbs")
                .role(Role::Navigation)
                .aria_label("Address. Click to type a path.")
                .flex_1()
                .h_full()
                .min_w_0()
                .overflow_x_scroll()
                .track_scroll(&crumb_scroll)
                .cursor_text()
                .on_click(cx.listener(|this, _, window, cx| this.edit_path(&EditPath, window, cx)));
            for (ix, (label, loc)) in crumbs.into_iter().enumerate() {
                let crumb = div()
                    .id(("crumb", ix))
                    .focusable()
                    .tab_stop(!self.drawing_unfocused)
                    .role(Role::Link)
                    .aria_label(SharedString::from(label.clone()))
                    .px_1p5()
                    .py_0p5()
                    .flex_shrink_0()
                    .rounded_sm()
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .when(ix == last, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .hover(move |d| d.bg(hover))
                    .focus_visible(move |d| d.bg(active))
                    .on_click(cx.listener({
                        let loc = loc.clone();
                        move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.navigate(loc.clone(), window, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener({
                            let loc = loc.clone();
                            move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_tab_background(loc.clone(), cx);
                            }
                        }),
                    )
                    .child(label.clone());
                let crumb = match loc.dir() {
                    Some(d) => self.drop_target(crumb, d.to_path_buf(), Some(self.tab().id), cx),
                    None => crumb,
                };
                row = row.child(crumb);
                // The arrow after a crumb lists its subfolders (siblings of the next crumb).
                let children_of: Option<Location> = match &loc {
                    Location::Dir(_) | Location::ThisPc | Location::Server(_) => Some(loc.clone()),
                    _ => None,
                };
                if let Some(of) = children_of.filter(|_| ix < last || matches!(loc, Location::Dir(_))) {
                    row = row.child(
                        div()
                            .id(("crumb-children", ix))
                            .focusable()
                            .tab_stop(!self.drawing_unfocused)
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!("Folders in {label}")))
                            .flex_shrink_0()
                            .px_0p5()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .hover(move |d| d.bg(hover))
                            .focus_visible(move |d| d.bg(active))
                            .tooltip(tip(format!("Folders in {label}")))
                            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.crumb_children_menu(of.clone(), ev.position(), window, cx);
                            }))
                            .child(icon("icons/chevron-right.svg").xsmall().text_color(muted)),
                    );
                }
            }
            // Like Explorer, keep a strip of empty bar after the crumbs so a long path still
            // leaves somewhere to click to type or copy it.
            h_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .child(row)
                .child(
                    div()
                        .id("address-edit-area")
                        .flex_shrink_0()
                        .w(px(48.))
                        .h_full()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| this.edit_path(&EditPath, window, cx))),
                )
                .into_any_element()
        };

        let completions = (editing_path && !self.completions.is_empty()).then(|| {
            let highlighted = self.completion_ix;
            deferred(
                v_flex()
                    .id("completions")
                    .role(Role::ListBox)
                    .aria_label("Folder suggestions")
                    .absolute()
                    .top(px(34.))
                    .left_0()
                    .right_0()
                    .py_1()
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .bg(popover)
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .shadow_lg()
                    .occlude()
                    .children(self.completions.iter().enumerate().map(|(i, c)| {
                        h_flex()
                            .id(("completion", i))
                            .role(Role::ListBoxOption)
                            .aria_selected(highlighted == Some(i))
                            .aria_label(SharedString::from(c.clone()))
                            .px_3()
                            .h(px(26.))
                            .gap_2()
                            .text_sm()
                            .cursor_pointer()
                            .when(highlighted == Some(i), |d| d.bg(active))
                            .hover(move |d| d.bg(hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.pick_completion(i, window, cx);
                                }),
                            )
                            .child(icon("icons/folder.svg").xsmall().text_color(muted))
                            .child(div().truncate().child(c.clone()))
                    })),
            )
            .with_priority(2)
        });

        let in_search = matches!(tab.location, Location::Search { .. });
        let filtering = !tab.filter.is_empty();
        let scope_hint = if in_search {
            "Filters these results"
        } else if filtering && tab.location.dir().is_some() {
            "Filtering this folder · Enter: search subfolders"
        } else {
            ""
        };
        let history_btn = |this: &Self, id: &'static str, back: bool, can: bool, cx: &mut Context<Self>| {
            let (label, key) = if back { ("Back (Alt+Left, Backspace)", "Back") } else { ("Forward (Alt+Right)", "Forward") };
            this.button(id, Some(if back { "icons/arrow-left.svg" } else { "icons/arrow-right.svg" }), None, &format!("{label}. Right-click for history."), can, cx, move |this, _, w, cx| {
                if back { this.go_back(&Back, w, cx) } else { this.go_forward(&Forward, w, cx) }
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    let items = this.history_menu();
                    this.open_menu(&format!("{key} history"), ev.position, items, w, cx);
                }),
            )
        };

        h_flex()
            .id("toolbar")
            .role(Role::Toolbar)
            .aria_label("Navigation")
            .h(px(44.))
            .px_2()
            .gap_1()
            .flex_shrink_0()
            // Same shade as the active tab, so the tab flows into the address row (like Explorer).
            .bg(cx.theme().tab_active)
            .child(history_btn(self, "back", true, can_back, cx))
            .child(history_btn(self, "forward", false, can_fwd, cx))
            .child(
                self.button("recent", Some("icons/chevron-down.svg"), None, "Recent locations", can_back || can_fwd, cx, |this, ev, w, cx| {
                    let items = this.history_menu();
                    this.open_menu("Recent locations", ev.position(), items, w, cx);
                })
                .px(px(3.)),
            )
            .child(self.button("up", Some("icons/arrow-up.svg"), None, "Up (Alt+Up)", can_up, cx, |this, _, w, cx| this.go_up(&Up, w, cx)))
            .child(self.button("refresh", Some("icons/refresh-cw.svg"), None, "Refresh (F5)", true, cx, |this, _, w, cx| this.refresh(&Refresh, w, cx)))
            .child({
                // One box for both the path and search: the search button (or Ctrl+F) swaps the
                // breadcrumbs for the search field; the path button (or a click) types a path.
                let searching = !editing_path && ((self.search_open && live) || filtering);
                let accent = cx.theme().primary;
                let lead: AnyElement = if searching {
                    icon(if in_search { "icons/list-filter.svg" } else { "icons/search.svg" }).small().text_color(muted).flex_shrink_0().into_any_element()
                } else {
                    div()
                        .id("location-icon")
                        .role(Role::Button)
                        .aria_label("Parent folders")
                        .flex_shrink_0()
                        .p(px(2.))
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(move |d| d.bg(hover))
                        .tooltip(tip("Parent folders"))
                        .on_click(cx.listener(|this, ev: &ClickEvent, w, cx| {
                            cx.stop_propagation();
                            let items = this.crumbs_menu();
                            this.open_menu("Parent folders", ev.position(), items, w, cx);
                        }))
                        .child(self.native(location_source(&tab.location), 16., location_fallback(&tab.location), muted))
                        .into_any_element()
                };
                let body: AnyElement = if searching && !live {
                    div()
                        .id("filter-text")
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .cursor_text()
                        .child(tab.filter.clone())
                        .on_click(cx.listener(|this, _, w, cx| this.focus_filter(&FocusFilter, w, cx)))
                        .into_any_element()
                } else if searching {
                    h_flex()
                        .key_context("FilterBox")
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().flex_1().min_w_0().child(Input::new(&self.filter_input).appearance(false)))
                        .when(!scope_hint.is_empty(), |d| d.child(div().flex_shrink_0().text_xs().text_color(muted).whitespace_nowrap().child(scope_hint)))
                        .when(filtering, |d| {
                            d.child(
                                self.button("clear-filter", Some("icons/x.svg"), None, "Clear search (Esc)", true, cx, |this, _, w, cx| {
                                    this.clear_filter(&ClearFilter, w, cx)
                                })
                                .h(px(24.)),
                            )
                        })
                        .into_any_element()
                } else {
                    address
                };
                h_flex()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h(px(32.))
                    .ml_2()
                    .pl_2()
                    .pr_1()
                    .gap_1()
                    .text_sm()
                    .rounded_md()
                    .border_1()
                    .border_color(if searching { accent } else { border })
                    .bg(input_bg)
                    .child(lead)
                    .child(body)
                    .child(
                        self.button("open-terminal", Some("icons/square-terminal.svg"), None, "Open in Terminal", tab.location.dir().is_some(), cx, |this, _, _, _| {
                            if let Some(dir) = this.tab().location.dir().map(Path::to_path_buf) {
                                this.open_terminal(dir);
                            }
                        })
                        .h(px(26.))
                        .text_color(muted),
                    )
                    .child(
                        self.button("search", Some("icons/search.svg"), None, "Search (Ctrl+F)", true, cx, |this, _, w, cx| {
                            this.focus_filter(&FocusFilter, w, cx)
                        })
                        .h(px(26.))
                        .text_color(if searching { accent } else { muted }),
                    )
                    .children(completions)
            })
    }

    /// `bottom`: drawn under the panes in split view, so the divider goes on top.
    fn render_command_bar(&self, bottom: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let has_dir = self.tab().location.dir().is_some();
        let memo = self.render_selection();
        let sel = &memo.entries;
        let real = sel.iter().any(|e| e.is_real());
        let single = sel.len() == 1;
        let clip = win::clipboard_has_files();
        let border = cx.theme().border;
        let sep = || div().w(px(1.)).h(px(20.)).mx_1().bg(border);
        let can_undo = !self.undo_stack.is_empty();
        let undo_label = match self.undo_stack.last() {
            Some(step) => format!("Undo {} (Ctrl+Z)", step.describe()),
            None => "Nothing to undo (Ctrl+Z)".to_string(),
        };
        let mode = self.tab().mode;
        let in_bin = self.tab().location == Location::RecycleBin;
        let bar = h_flex()
            .id("commands")
            .role(Role::Toolbar)
            .aria_label("Commands")
            .h(px(38.))
            .px_2()
            .gap_0p5()
            .flex_shrink_0()
            .when(bottom, |d| d.border_t_1())
            .when(!bottom, |d| d.border_b_1())
            .border_color(border)
            .overflow_x_scroll();
        let bar = if in_bin {
            bar.child(self.button("cmd-restore", Some("icons/rotate-ccw.svg"), Some("Restore"), "Restore the selected items to where they were deleted from", !sel.is_empty(), cx, |this, _, _, _| {
                this.restore_selected()
            }))
            .child(self.button("cmd-purge", Some("icons/trash-2.svg"), Some("Delete permanently"), "Permanently delete the selected items", !sel.is_empty(), cx, |this, _, w, cx| {
                this.purge_selected(w, cx)
            }))
            .child(sep())
            .child(self.button("cmd-winbin", Some("icons/external-link.svg"), Some("Windows Recycle Bin"), "Open the Recycle Bin in Windows Explorer", true, cx, |_, _, _, _| {
                win::open_recycle_bin()
            }))
        } else {
            bar.child(self.button("cmd-new", Some("icons/plus.svg"), Some("New"), "New folder or file", has_dir, cx, |this, ev, w, cx| {
                let items = this.new_menu();
                this.open_menu("New", ev.position(), items, w, cx);
            }))
            .child(sep())
            .child(self.button("cmd-cut", Some("icons/scissors.svg"), None, "Cut (Ctrl+X)", real, cx, |this, _, w, cx| this.cut(&Cut, w, cx)))
            .child(self.button("cmd-copy", Some("icons/copy.svg"), None, "Copy (Ctrl+C)", real, cx, |this, _, w, cx| this.copy(&Copy, w, cx)))
            .child(self.button("cmd-paste", Some("icons/clipboard-paste.svg"), None, "Paste (Ctrl+V)", has_dir && clip, cx, |this, _, w, cx| this.paste(&Paste, w, cx)))
            .child(self.button("cmd-rename", Some("icons/pencil.svg"), None, "Rename (F2)", single && real, cx, |this, _, w, cx| this.rename_selected(&Rename, w, cx)))
            .child(self.button("cmd-delete", Some("icons/trash.svg"), None, "Delete to Recycle Bin (Del)", real, cx, |this, _, w, cx| this.delete(&Delete, w, cx)))
            .child(self.button("cmd-copypath", Some("icons/clipboard-copy.svg"), None, "Copy as path (Ctrl+Shift+C)", true, cx, |this, _, w, cx| this.copy_path(&CopyPath, w, cx)))
        };
        bar.child(self.button("cmd-undo", Some("icons/undo-2.svg"), None, &undo_label, can_undo, cx, |this, _, w, cx| this.undo(&Undo, w, cx)))
            .child(sep())
            .child(self.button("cmd-sort", Some("icons/arrow-down-up.svg"), Some("Sort"), "Sort", true, cx, |this, ev, w, cx| {
                let items = this.sort_menu(cx);
                this.open_menu("Sort", ev.position(), items, w, cx);
            }))
            .child(self.button(
                "cmd-mode",
                Some(match mode {
                    ViewMode::Details => "icons/list.svg",
                    ViewMode::List => "icons/align-justify.svg",
                    _ => "icons/layout-grid.svg",
                }),
                Some(mode.label()),
                &format!("View: {} (Ctrl+wheel, Ctrl+Shift+2…6)", mode.label()),
                true,
                cx,
                |this, ev, w, cx| {
                    let items = this.view_modes_menu(cx);
                    this.open_menu("Layout", ev.position(), items, w, cx);
                },
            ))
            .child(self.button("cmd-view", Some("icons/eye.svg"), Some("View"), "View options", true, cx, |this, ev, w, cx| {
                let items = this.view_menu(cx);
                this.open_menu("View", ev.position(), items, w, cx);
            }))
            .child(self.button("cmd-preview", Some("icons/panel-right.svg"), None, "Preview pane (Alt+P)", true, cx, |this, _, w, cx| {
                this.toggle_preview(&TogglePreview, w, cx)
            }))
            .child(div().flex_1())
            .child(self.button("cmd-history", Some("icons/list-ordered.svg"), None, "Operation history (Ctrl+Shift+H)", true, cx, |this, _, w, cx| {
                this.show_history(&ShowHistory, w, cx)
            }))
            .child(self.button("cmd-more", Some("icons/ellipsis.svg"), None, "More", true, cx, |this, ev, w, cx| {
                let items = if this.tab().selected.is_empty() { this.background_menu(cx) } else { this.item_menu(cx) };
                this.open_menu("More", ev.position(), items, w, cx);
            }))
    }

    fn render_banners(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, warning, border, fg) = (theme.muted_foreground, theme.warning, theme.border, theme.foreground);
        let tab = self.tab();
        let mut col = v_flex().flex_shrink_0();
        if let Location::Search { root, query } = &tab.location {
            let info_state = tab.search.as_ref().map(|i| i.state);
            let skipped = tab.search.as_ref().map(|i| i.skipped_count).unwrap_or(0);
            let running = tab.loading;
            col = col.child(
                h_flex()
                    .id("search-banner")
                    .role(Role::Status)
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .border_b_1()
                    .border_color(border)
                    .child(icon(if running { "icons/loader-circle.svg" } else { "icons/search.svg" }).xsmall())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_color(fg).child(format!("Searching subfolders of {} for “{query}”", root.display())))
                            .child(div().truncate().child(search_summary(tab))),
                    )
                    .when(skipped > 0 && !running, |d| {
                        d.child(
                            self.button("search-skipped", Some("icons/triangle-alert.svg"), Some("Skipped folders"), "Show folders that couldn't be searched", true, cx, |this, _, w, cx| {
                                this.show_skipped(w, cx)
                            })
                            .text_color(warning),
                        )
                    })
                    .when(running, |d| {
                        d.child(self.button("stop-search", Some("icons/circle-stop.svg"), Some("Stop"), "Stop searching (keeps results so far)", true, cx, |this, _, _, cx| this.stop_loading(cx)))
                    })
                    .when(!running, |d| {
                        d.child(self.button("rerun-search", Some("icons/refresh-cw.svg"), Some(if info_state == Some(SearchState::Stopped) { "Search again" } else { "Rerun" }), "Run this search again", true, cx, |this, _, _, cx| this.rerun_search(cx)))
                    })
                    .child(self.button("clear-search", Some("icons/x.svg"), Some("Clear search"), "Back to the folder", true, cx, |this, _, w, cx| this.clear_search(w, cx))),
            );
        } else {
            if tab.show_loading() || tab.partial {
                let text = if tab.loading {
                    format!("Loading {}… {} items so far", tab.location.title(), tab.entries.len())
                } else {
                    "Loading was stopped; this folder may have more items. Press F5 to load everything.".into()
                };
                col = col.child(
                    h_flex()
                        .id("loading")
                        .role(Role::Status)
                        .px_3()
                        .py_1()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(icon(if tab.loading { "icons/loader-circle.svg" } else { "icons/info.svg" }).xsmall())
                        .child(div().flex_1().truncate().child(text))
                        .when(tab.loading, |d| {
                            d.child(self.button("stop-loading", Some("icons/circle-stop.svg"), Some("Stop"), "Stop loading", true, cx, |this, _, _, cx| this.stop_loading(cx)))
                        }),
                );
            }
        }
        col
    }

    // ---- sidebar ----------------------------------------------------------------------------------

    fn render_sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, border, muted, hover, ring) = (
            theme.sidebar,
            theme.sidebar_border,
            theme.muted_foreground,
            theme.list_hover,
            theme.ring,
        );
        let width = cx.global::<Prefs>().sidebar_width;
        // Shown collections, each its own section: (collection, expanded and empty).
        let shown: Vec<crate::prefs::Collection> = self.shown_collections(cx).cloned().collect();
        // A collection drag ended while the sidebar marked a spot: move it there (whatever
        // element the pointer was released over).
        if !cx.has_active_drag() && self.collection_drop_pending() {
            cx.defer_in(window, |this, _, cx| this.drop_collection(cx));
        }
        // The same for a collection item.
        if !cx.has_active_drag() && self.pin_drop_pending() {
            cx.defer_in(window, |this, window, cx| this.drop_pin(window.modifiers().control, cx));
        }
        let pin_marker = self.pin_marker_at(cx);
        let sidebar_width = cx.global::<Prefs>().sidebar_width;
        let items_in = |id: u64| shown.iter().find(|w| w.id == id).map_or(0, |w| w.folders.len());
        let k = shown.len();
        let text_size = explorer_text_size(cx);
        let heading = |text: &'static str| div().px_3().pt_3().pb_1().text_size(text_size).text_color(muted).child(text);
        let (quick_open, drives_open) = (cx.global::<Prefs>().sidebar_quick_open, cx.global::<Prefs>().sidebar_drives_open);
        let quick_heading = |cx: &mut Context<Self>| {
            h_flex()
                .id("section-quick")
                .role(Role::Button)
                .aria_label("Quick access")
                .aria_expanded(quick_open)
                .tab_stop(true)
                .pl_1()
                .pr_2()
                .h(px(SIDEBAR_ROW_HEIGHT))
                .gap_1()
                .rounded_md()
                .cursor_pointer()
                .text_size(text_size)
                .text_color(muted)
                .border_1()
                .border_color(transparent_black())
                .focus_visible(move |s| s.border_color(ring))
                .hover(move |d| d.bg(hover))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_quick_access(cx)))
                .child(sidebar_chevron(if quick_open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }, muted))
                .child("Quick access")
        };
        let empty_hint = |id: u64, cx: &mut Context<Self>| {
            div()
                .id(("collection-empty", id as usize))
                // A dragged collection over an empty one's hint goes after it.
                .on_drag_move::<DraggedCollection>(cx.listener(move |this, ev: &DragMoveEvent<DraggedCollection>, _, cx| {
                    if ev.bounds.contains(&ev.event.position) {
                        let dragged = ev.drag(cx).id;
                        this.collection_drag_over(dragged, id, true, cx);
                    }
                }))
                .mx_1()
                .px_2()
                .py_2()
                .rounded_md()
                .border_1()
                .border_dashed()
                .border_color(border)
                .text_size(text_size)
                .text_color(muted)
                .whitespace_normal()
                .child("Drag files or folders onto the heading, or right-click one → Add to collection…")
                .into_any_element()
        };
        let focused = window.last_input_was_keyboard() && self.sidebar_focus.is_focused(window);
        let current = self.tab().location.clone();
        let targets = self.sidebar_targets(cx);

        let mut col = v_flex()
            .id("sidebar")
            .key_context("Sidebar")
            .track_focus(&self.sidebar_focus)
            .role(Role::Tree)
            .aria_label("Navigation pane")
            .flex_1()
            .min_h_0()
            .p(px(SIDEBAR_PADDING))
            .gap(px(SIDEBAR_ROW_GAP))
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .bg(bg)
            .on_action(cx.listener(Self::sidebar_next))
            .on_action(cx.listener(Self::sidebar_prev))
            .on_action(cx.listener(Self::sidebar_open))
            .on_action(cx.listener(Self::sidebar_expand))
            .on_action(cx.listener(Self::sidebar_collapse))
            .on_action(cx.listener(Self::pin_up))
            .on_action(cx.listener(Self::pin_down));

        // Home sits above the sections. Draw each section's heading and divider before its rows.
        let section_of = |t: &SidebarTarget| match t.kind {
            SidebarKind::Home => None,
            SidebarKind::Quick | SidebarKind::RecycleBin => Some(0),
            SidebarKind::ThisPc | SidebarKind::Drive | SidebarKind::Tree => Some(1),
            SidebarKind::Pin => Some(2 + shown.iter().position(|w| w.id == t.collection).unwrap_or(0)),
        };
        // Children added to `col` so far (to scroll a collection revealed by Quickdraw into view).
        let children = std::cell::Cell::new(0usize);
        let mut next_section = 0;
        let mut open_sections = |upto: usize, col: Stateful<Div>, cx: &mut Context<Self>| -> Stateful<Div> {
            let mut col = col;
            while next_section <= upto {
                if next_section <= 1 || (next_section == 2 && k > 0) {
                    col = col.child(
                        div()
                            .flex_shrink_0()
                            .mx_2()
                            .my(px(12.))
                            // The row gap already supplies most of the space below Home.
                            .when(next_section == 0, |d| d.mt(px(SIDEBAR_PADDING - SIDEBAR_ROW_GAP)))
                            .h(px(1.))
                            .bg(border),
                    );
                    children.set(children.get() + 1);
                }
                col = match next_section {
                    0 => {
                        children.set(children.get() + 1);
                        col.child(quick_heading(cx))
                    }
                    1 => col,
                    x => {
                        let w = &shown[x - 2];
                        if self.sidebar_reveal.get() == Some(w.id) {
                            self.sidebar_reveal.set(None);
                            self.sidebar_scroll.scroll_to_item(children.get());
                        }
                        let col = col.child(self.render_collection_heading(w, cx));
                        children.set(children.get() + 1);
                        if w.collapsed || !w.folders.is_empty() {
                            col
                        } else {
                            children.set(children.get() + 1);
                            col.child(empty_hint(w.id, cx))
                        }
                    }
                };
                next_section += 1;
            }
            col
        };
        for (i, t) in targets.into_iter().enumerate() {
            if let Some(section) = section_of(&t) {
                col = open_sections(section, col, cx);
            }
            let is_current = t.location == current;
            let is_cursor = focused && i == self.sidebar_cursor;
            let indent = t.depth as f32 * 14.;
            let expanded = match &t.location {
                Location::ThisPc if t.kind == SidebarKind::ThisPc => drives_open,
                Location::Dir(p) if t.tree => self.tree.get(p).is_some_and(|n| n.expanded),
                _ => false,
            };
            let loading = match &t.location {
                Location::Dir(p) => self.tree.get(p).is_some_and(|n| n.loading),
                _ => false,
            };
            let drive = match (&t.kind, &t.location) {
                (SidebarKind::Drive, Location::Dir(p)) => self.drives.iter().find(|d| d.root == *p).cloned(),
                _ => None,
            };
            let source = match (&drive, &t.location) {
                _ if t.kind == SidebarKind::Home => None,
                (Some(d), _) => Some(icons::drive_source(d)),
                // A collection file: its type's icon (or its own, for programs and shortcuts).
                (None, Location::Dir(p)) if t.file => Some(icons::path_source(p, false)),
                (None, _) => location_source(&t.location),
            };
            let fallback = match t.kind {
                SidebarKind::Home => "icons/house.svg",
                _ if t.file => "icons/file.svg",
                _ => location_fallback(&t.location),
            };
            // Checked on a worker thread (never here: a sleeping drive would stall drawing).
            let missing = matches!(t.kind, SidebarKind::Pin) && matches!(&t.location, Location::Dir(p) if self.folder_missing(p));
            let loc = t.location.clone();
            let chevron: AnyElement = if t.tree {
                let is_this_pc = t.kind == SidebarKind::ThisPc;
                let p = t.location.dir().map(Path::to_path_buf);
                let path = if loading { "icons/loader-circle.svg" } else if expanded { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" };
                sidebar_chevron(path, muted)
                    .id(("tree-toggle", i))
                    .role(Role::Button)
                    .aria_label(if expanded { "Collapse" } else { "Expand" })
                    .rounded_sm()
                    .hover(move |d| d.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if is_this_pc {
                            this.toggle_sidebar_this_pc(i, cx);
                        } else if let Some(p) = p.clone() {
                            this.toggle_tree(p, cx);
                        }
                    }))
                    .into_any_element()
            } else {
                div().w(px(16.)).flex_shrink_0().into_any_element()
            };
            let mut row = h_flex()
                .id(("side", i))
                .role(Role::TreeItem)
                .aria_label(SharedString::from({
                    let name = match &t.hint {
                        Some(h) => format!("{}, in {h}", t.label),
                        None => t.label.clone(),
                    };
                    if is_current { format!("{name}, current location") } else { name }
                }))
                .aria_selected(is_current)
                .when(t.tree, |d| d.aria_expanded(expanded))
                .h(px(SIDEBAR_ROW_HEIGHT))
                .pl(px(4. + indent))
                .pr_2()
                .gap_1()
                .rounded_md()
                .text_size(text_size)
                .cursor_pointer()
                .border_1()
                .border_color(if is_cursor { ring } else { transparent_black() })
                .when(is_current, |d| d.bg(hover).font_weight(FontWeight::SEMIBOLD))
                .when(!is_current, |d| d.hover(move |d| d.bg(hover)))
                .when(missing || drive.as_ref().is_some_and(|d| !d.connected), |d| d.opacity(0.55))
                .on_click(cx.listener({
                    let (loc, file, kind) = (loc.clone(), t.file, t.kind);
                    move |this, _, window, cx| {
                        this.sidebar_cursor = i;
                        match (&loc, file) {
                            // Collection files open in their app.
                            (Location::Dir(p), true) => this.launch(p.clone()),
                            // Collection folders: their tab here, or a new one (never replacing a tab's location).
                            _ if kind == SidebarKind::Pin => this.open_collection_folder(loc.clone(), window, cx),
                            _ => this.navigate(loc.clone(), window, cx),
                        }
                    }
                }))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener({
                        let (loc, file) = (loc.clone(), t.file);
                        move |this, _, window, cx| match (&loc, file) {
                            // A file: its folder in a new tab, with the file selected.
                            (Location::Dir(p), true) => {
                                if let Some(parent) = p.parent() {
                                    this.open_tab_selecting(Location::Dir(parent.to_path_buf()), Some(p.clone()), window, cx)
                                }
                            }
                            _ => this.open_tab_background(loc.clone(), cx),
                        }
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let loc = loc.clone();
                        let (kind, collection) = (t.kind, t.collection);
                        move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let items = this.sidebar_menu(&loc, kind, collection, cx);
                            this.open_menu("Navigation item", ev.position, items, window, cx);
                        }
                    }),
                )
                .child(chevron)
                .child(self.native(source, 16., fallback, muted))
                .child(div().min_w_0().truncate().when(t.hint.is_none(), |d| d.flex_1()).child(t.label.clone()))
                // Where a same-named collection item is (faint, and the first thing to give way).
                .when_some(t.hint.clone(), |d, h| {
                    d.child(div().flex_1().min_w(px(24.)).truncate().text_color(muted).child(h))
                });
            if let (Some(pin), Location::Dir(path)) = (t.pin, &t.location) {
                let (title, collection_id) = (t.label.clone(), t.collection);
                row = row
                    // A dragged collection over this collection's items goes after it.
                    .on_drag_move::<DraggedCollection>(cx.listener(move |this, ev: &DragMoveEvent<DraggedCollection>, _, cx| {
                        // Taller by the gap between rows, so the line doesn't flicker off between them.
                        let b = ev.bounds.dilate(px(SIDEBAR_ROW_GAP / 2.));
                        if b.contains(&ev.event.position) {
                            let dragged = ev.drag(cx).id;
                            this.collection_drag_over(dragged, collection_id, true, cx);
                        }
                    }))
                    .on_drag(DraggedPin { ix: pin, title, collection: collection_id, path: path.clone() }, move |d: &DraggedPin, offset, _, cx: &mut App| {
                        // Beside the sidebar (rows start 8px in), clear of the drop line across it.
                        cx.new(|_| DragChip { right_of: Some(px(sidebar_width)), below: false, offset, text: format!("Move “{}”", d.title) })
                    })
                    // A dragged item over this one goes before it (upper half) or after it; a
                    // line marks the spot and the move happens when the drag ends (`drop_pin`).
                    // Into another collection it's moved there (Ctrl: copied).
                    .on_drag_move::<DraggedPin>(cx.listener(move |this, ev: &DragMoveEvent<DraggedPin>, _, cx| {
                        let b = ev.bounds.dilate(px(SIDEBAR_ROW_GAP / 2.));
                        if b.contains(&ev.event.position) {
                            let d = ev.drag(cx);
                            let at = pin + usize::from(ev.event.position.y > ev.bounds.center().y);
                            let drop = crate::explorer::PinDrop { from: d.collection, ix: d.ix, path: d.path.clone(), to: collection_id, at };
                            this.pin_drag_over(drop, cx);
                        }
                    }))
                    .relative()
                    .when_some(pin_marker.filter(|(c, at, _)| *c == collection_id && *at == pin), |d, (_, _, idle)| {
                        d.child(collection_drop_line(px(-SIDEBAR_ROW_GAP / 2. - 1.), idle, cx))
                    })
                    .when_some(pin_marker.filter(|(c, at, _)| *c == collection_id && *at == pin + 1 && pin + 1 == items_in(collection_id)), |d, (_, _, idle)| {
                        // After the last item: under it.
                        d.child(collection_drop_line(px(SIDEBAR_ROW_HEIGHT + SIDEBAR_ROW_GAP / 2. - 1.), idle, cx))
                    });
            } else if matches!(t.kind, SidebarKind::Tree | SidebarKind::Drive) && drive.as_ref().is_none_or(|d| d.connected) {
                if let Location::Dir(p) = &t.location {
                    let folder = DraggedFolder { path: p.clone(), title: t.label.clone() };
                    row = row.on_drag(folder, |d: &DraggedFolder, _, _, cx: &mut App| cx.new(|_| DragChip { right_of: None, below: false, offset: Default::default(), text: d.title.clone() }));
                }
            }
            let row = match t.location.dir() {
                Some(d) if !t.file && drive.as_ref().is_none_or(|d| d.connected) => self.drop_target(row, d.to_path_buf(), None, cx),
                _ => row,
            };
            let mut item = v_flex().child(row);
            if let Some(d) = &drive {
                if !d.connected {
                    item = item.child(div().pl(px(40. + indent)).text_size(text_size).text_color(muted).child(d.status_text()));
                }
            }
            col = col.child(item);
            children.set(children.get() + 1);
        }
        // Headings of sections with no rows after the last one (collapsed or empty collections).
        col = open_sections(k + 1, col, cx);
        // A dragged collection going after the last one: the line under the last section.
        if let Some((_, idle)) = self.collection_marker_at(cx).filter(|(at, _)| *at == shown.len()) {
            col = col.child(div().relative().h_0().child(collection_drop_line(px(-SIDEBAR_ROW_GAP / 2. - 1.), idle, cx)));
        }
        if self.prefs(cx).show_network {
            col = col.child(heading("Network"));
            col = col.child(
                self.plain_button("browse-server", Some("icons/network.svg"), Some("Open a server…"), "Type \\\\server to list its shared folders", true, cx, |this, _, w, cx| {
                    this.edit_path(&EditPath, w, cx);
                    this.path_input.update(cx, |s, cx| s.set_value("\\\\", w, cx));
                })
                .h(px(SIDEBAR_ROW_HEIGHT))
                .px_3()
                .text_size(text_size)
                .text_color(muted),
            );
        }

        let settings = self
            .plain_button("open-settings", Some("icons/settings.svg"), Some("Settings"), "Open Settings", true, cx, |this, _, w, cx| {
                this.open_settings(w, cx)
            })
            .w_full()
            .h(px(SIDEBAR_ROW_HEIGHT))
            .px_3()
            .text_size(text_size)
            .when(current == Location::Settings, |d| d.bg(hover));
        let panel = v_flex()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(bg)
            .child(col)
            .child(div().px_2().py_2().border_t_1().border_color(border).child(settings));
        h_flex().h_full().flex_shrink_0().child(panel).child(
            div()
                .id("sidebar-resize")
                .role(Role::Splitter)
                .aria_label("Resize sidebar")
                .w(px(5.))
                .h_full()
                .cursor(CursorStyle::ResizeLeftRight)
                .border_r_1()
                .border_color(border)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.start_resize(ResizeTarget::Sidebar, ev.position.x, cx)
                    }),
                ),
        )
    }

    /// A collection's sidebar heading: click to collapse / expand, ⋯ (or right-click) for its
    /// menu. Dropping folders on it adds them to the collection.
    fn render_collection_heading(&self, w: &crate::prefs::Collection, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover, drop_bg, ring) = (theme.muted_foreground, theme.list_hover, theme.drop_target, theme.ring);
        let (id, name, count, open) = (w.id, w.name.clone(), w.folders.len(), !w.collapsed);
        let pos = self.shown_collections(cx).position(|x| x.id == id).unwrap_or(usize::MAX);
        let sidebar_width = cx.global::<Prefs>().sidebar_width;
        let marker = self.collection_marker_at(cx);
        let (c_icon, c_tint) = (w.icon_path(), Self::collection_tint(w).unwrap_or(muted));
        let key = id as usize;
        // Items dragged from the file list: real files and folders (all of them, or none).
        let items_of = |this: &Explorer, paths: &[PathBuf]| -> Option<crate::explorer::AddItems> {
            let entries = &this.tab().entries;
            paths
                .iter()
                .map(|p| entries.iter().find(|e| e.path == *p && e.is_real()).map(|e| (p.clone(), !e.is_dir)))
                .collect::<Option<Vec<_>>>()
                .filter(|v| !v.is_empty())
        };
        let cue = format!("Add to {name}");
        let (cue1, cue2) = (cue.clone(), cue);
        let to_name = name.clone();
        let toggle = h_flex()
            .id(("collection-toggle", key))
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "{name}, {}, {}",
                crate::explorer::items_text(count),
                if open { "expanded" } else { "collapsed" }
            )))
            .aria_expanded(open)
            .tab_stop(true)
            .flex_1()
            .min_w_0()
            .h_full()
            .pl(px(3.))
            .pr_1()
            .gap_1()
            .rounded_sm()
            .cursor_pointer()
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(ring))
            .hover(move |d| d.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_collection_collapsed(id, cx)))
            .child(sidebar_chevron(if open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }, muted))
            .child(icon(c_icon).w(px(16.)).h(px(16.)).text_color(c_tint).flex_shrink_0())
            .child(div().min_w_0().truncate().child(name.clone()));
        let more = self
            .plain_button(("collection-more", key), Some("icons/ellipsis.svg"), None, &format!("{name} options"), true, cx, move |this, ev, w, cx| {
                let at = if ev.position() == Point::default() { this.cursor_menu_position() } else { ev.position() };
                this.open_collection_menu(id, at, w, cx)
            })
            .h(px(22.))
            .px(px(3.))
            .text_color(muted);
        h_flex()
            .id(("collection-heading", key))
            .relative()
            .h(px(SIDEBAR_ROW_HEIGHT))
            .gap_0p5()
            .rounded_md()
            // Collapsed collections recede (full strength again under the pointer).
            .when(!open, |d| d.opacity(0.5).hover(|s| s.opacity(1.)))
            .text_size(explorer_text_size(cx))
            .text_color(muted)
            .border_1()
            .border_color(transparent_black())
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    this.open_collection_menu(id, ev.position, w, cx)
                }),
            )
            // Drag the heading to reorder the collections (a line marks where it will land).
            .on_drag(DraggedCollection { id, name: name.clone() }, move |d: &DraggedCollection, offset, _, cx: &mut App| {
                cx.new(|_| DragChip { right_of: Some(px(sidebar_width)), below: false, offset, text: format!("Move “{}”", d.name) })
            })
            // A dragged collection over a heading goes before it (after it: the lower half of a
            // collapsed one, which has no items below to point at). A line marks the spot; the
            // move happens when the drag ends (`drop_collection`).
            .on_drag_move::<DraggedCollection>(cx.listener(move |this, ev: &DragMoveEvent<DraggedCollection>, _, cx| {
                // Include the gap above the heading.
                let b = Bounds::from_corners(ev.bounds.origin - point(px(0.), px(SIDEBAR_ROW_GAP / 2.)), ev.bounds.bottom_right());
                if b.contains(&ev.event.position) {
                    let below = !open && ev.event.position.y > ev.bounds.center().y;
                    let dragged = ev.drag(cx).id;
                    this.collection_drag_over(dragged, id, below, cx);
                }
            }))
            .when_some(marker.filter(|(at, _)| *at == pos), |d, (_, idle)| d.child(collection_drop_line(px(-SIDEBAR_ROW_GAP / 2. - 1.), idle, cx)))
            // An item from another collection: moved here (Ctrl: copied).
            .drag_over::<DraggedPin>(move |s, d: &DraggedPin, _, _| if d.collection != id { s.bg(drop_bg).border_color(ring) } else { s })
            .on_drag_move::<DraggedPin>(cx.listener(move |this, ev: &DragMoveEvent<DraggedPin>, _, cx| {
                if ev.bounds.contains(&ev.event.position) && ev.drag(cx).collection != id {
                    let verb = if ev.event.modifiers.control { "Copy" } else { "Move" };
                    this.show_drop_hint(PathBuf::new(), format!("{verb} to {to_name}"), true, ev.event.position);
                }
            }))
            .on_drop(cx.listener(move |this, d: &DraggedPin, window, cx| {
                this.clear_drop_hint();
                if d.collection != id {
                    this.transfer_pin(d.collection, id, d.path.clone(), None, window.modifiers().control, cx)
                }
            }))
            .drag_over::<DraggedFolder>(move |s, _, _, _| s.bg(drop_bg).border_color(ring))
            .drag_over::<DraggedItems>(move |s, _, _, _| s.bg(drop_bg).border_color(ring))
            .on_drag_move::<DraggedItems>(cx.listener(move |this, ev: &DragMoveEvent<DraggedItems>, _, cx| {
                if ev.bounds.contains(&ev.event.position) {
                    let ok = items_of(this, &ev.drag(cx).paths.borrow()).is_some();
                    let text = if ok { cue1.clone() } else { "These items can't be added to a collection".into() };
                    this.show_drop_hint(PathBuf::new(), text, ok, ev.event.position);
                }
            }))
            .on_drag_move::<DraggedFolder>(cx.listener(move |this, ev: &DragMoveEvent<DraggedFolder>, _, _| {
                if ev.bounds.contains(&ev.event.position) {
                    this.show_drop_hint(PathBuf::new(), cue2.clone(), true, ev.event.position);
                }
            }))
            .on_drop(cx.listener(move |this, d: &DraggedItems, _, cx| {
                this.clear_drop_hint();
                match items_of(this, &d.paths.borrow()) {
                    Some(items) => this.add_dropped_to_collection(id, items, cx),
                    None => this.announce("These items can't be added to a collection"),
                }
            }))
            .on_drop(cx.listener(move |this, d: &DraggedFolder, _, cx| {
                this.clear_drop_hint();
                this.add_dropped_to_collection(id, vec![(d.path.clone(), false)], cx)
            }))
            .child(toggle)
            .child(more)
            .into_any_element()
    }

    // ---- file list ---------------------------------------------------------------------------------

    /// The Details columns actually shown at the current width.
    pub(crate) fn columns(&self, cx: &App) -> Columns {
        let p = cx.global::<Prefs>();
        let loc = &self.tab().location;
        let wanted = Columns {
            name: p.col_name,
            folder: matches!(loc, Location::Search { .. } | Location::RecycleBin).then_some(p.col_folder),
            date: p.show_col_date.then_some(p.col_date),
            kind: p.show_col_type.then_some(p.col_type),
            size: p.show_col_size.then_some(p.col_size),
            checkbox: p.show_checkboxes,
        };
        Columns::fit(wanted, f32::from(self.list_bounds.get().size.width).max(300.))
    }

    fn checkbox(&self, id: impl Into<ElementId>, checked: bool, label: String, cx: &mut Context<Self>, on: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> Stateful<Div> {
        let muted = cx.theme().muted_foreground;
        div()
            .id(id.into())
            .role(Role::CheckBox)
            .aria_toggled(if checked { Toggled::True } else { Toggled::False })
            .aria_label(SharedString::from(label))
            .w(px(20.))
            .flex_shrink_0()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                on(this, w, cx)
            }))
            .child(icon(if checked { "icons/square-check.svg" } else { "icons/square.svg" }).small().text_color(muted))
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, hover, ring) = (theme.border, theme.muted_foreground, theme.list_hover, theme.ring);
        let t = self.tab();
        let (sort, asc) = (t.sort, t.ascending);
        let cols = self.columns(cx);
        let arrow = if asc { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" };
        let in_bin = t.location == Location::RecycleBin;
        let all_selected = !t.entries.is_empty() && t.selected.len() == t.entries.len();
        let tab = t.id;

        let column = |id: &'static str, label: &'static str, key: SortKey, resize: Option<ResizeTarget>, cx: &mut Context<Self>| {
            let state = if sort == key { if asc { ", sorted ascending" } else { ", sorted descending" } } else { "" };
            h_flex()
                .id(id)
                .relative()
                .focusable()
                .tab_stop(!self.drawing_unfocused)
                .role(Role::ColumnHeader)
                .aria_label(SharedString::from(format!("{label}{state}. Activate to sort; right-click to choose columns.")))
                .h_full()
                .px_2()
                .gap_1()
                .min_w_0()
                .cursor_pointer()
                .border_1()
                .border_color(transparent_black())
                .focus_visible(move |s| s.border_color(ring))
                .hover(move |d| d.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| this.set_sort(key, cx)))
                .child(div().truncate().child(label))
                .when(sort == key, |d| d.child(icon(arrow).xsmall()))
                .when_some(resize, |d, target| {
                    d.child(
                        div()
                            .id(SharedString::from(format!("{id}-resize")))
                            .absolute()
                            .right(px(-3.))
                            .top_0()
                            .h_full()
                            .w(px(6.))
                            .cursor(CursorStyle::ResizeLeftRight)
                            .tooltip(tip("Drag to resize · double-click to fit"))
                            .hover(|d| d.bg(gpui_kit::blue().opacity(0.35)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.start_resize(target, ev.position.x, cx)
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.end_resize(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                if ev.click_count() >= 2 {
                                    this.end_resize(cx);
                                    this.autofit_column(target, cx);
                                }
                            })),
                    )
                })
        };

        h_flex()
            .id("header")
            .role(Role::Row)
            .h(px(32.))
            .flex_shrink_0()
            .px(px(PAD_X + 8.))
            .text_size(explorer_text_size(cx))
            .text_color(muted)
            .border_b_1()
            .border_color(border)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let items = this.columns_menu(cx);
                    this.open_menu("Columns", ev.position, items, window, cx);
                }),
            )
            .when(cols.checkbox, |d| d.child(self.checkbox("check-all", all_selected, "Select all".into(), cx, move |this, _, cx| this.toggle_all(tab, cx))))
            .child(column("col-name", "Name", SortKey::Name, Some(ResizeTarget::Name), cx).w(px(cols.name)).flex_shrink_0().pl(px(26.)))
            .when_some(cols.folder, |d, w| {
                d.child(column("col-folder", if in_bin { "Original location" } else { "Folder" }, SortKey::Folder, Some(ResizeTarget::Folder), cx).w(px(w)).flex_shrink_0())
            })
            .when_some(cols.date, |d, w| {
                d.child(column("col-date", if in_bin { "Date deleted" } else { "Date modified" }, SortKey::Modified, Some(ResizeTarget::Date), cx).w(px(w)).flex_shrink_0())
            })
            .when_some(cols.kind, |d, w| d.child(column("col-type", "Type", SortKey::Kind, Some(ResizeTarget::Type), cx).w(px(w)).flex_shrink_0()))
            .when_some(cols.size, |d, w| d.child(column("col-size", "Size", SortKey::Size, Some(ResizeTarget::Size), cx).w(px(w)).flex_shrink_0().justify_end()))
            // Space after the last column stays empty (like Explorer).
            .child(div().flex_1())
    }

    /// Accessible description of an entry.
    fn a11y(e: &Entry) -> String {
        format!(
            "{}, {}{}{}",
            e.name,
            e.kind,
            if e.is_dir { String::new() } else { format!(", {}", e.size_text()) },
            e.modified.map(|_| format!(", {} {}", if e.original.is_some() { "deleted" } else { "modified" }, e.modified_text())).unwrap_or_default()
        )
    }

    /// Mouse handlers shared by every item surface (row, list line, icon cell).
    fn item_events(&self, el: Stateful<Div>, ix: usize, entry: &Entry, cx: &mut Context<Self>) -> Stateful<Div> {
        let folder = entry.is_dir && (entry.is_real() || entry.drive.as_ref().is_some_and(|d| d.connected) || entry.kind == "Network share");
        let path = entry.path.clone();
        // The tab and item as drawn: the click may come after a refresh or from another pane.
        let (tab, item) = (self.tab().id, entry.path.clone());
        el.on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
            cx.stop_propagation();
            this.click_row(tab, ix, &item, ev, window, cx);
        }))
        .when(folder, |d| {
            d.on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_tab_background(Location::Dir(path.clone()), cx);
                }),
            )
        })
    }

    /// A check box's toggle for item `ix` (`entry`) of the tab being drawn.
    fn toggle_item_handler(&self, ix: usize, entry: &Entry) -> impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static {
        let (tab, path) = (self.tab().id, entry.path.clone());
        move |this, w, cx| this.toggle_item(tab, ix, &path, w, cx)
    }

    /// Makes an item draggable: a whole Details row, a List line's icon + name, or an icon cell.
    fn drag_source(&self, el: Stateful<Div>, entry: &Entry, renaming: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        // Runs before the list's own mouse-down (children first), telling it not to start box selection.
        let pressed = self.press_on_item.clone();
        let el = el.on_mouse_down(MouseButton::Left, move |_, _, _| pressed.set(true));
        if !entry.is_real() || renaming {
            return el;
        }
        let explorer = cx.entity().downgrade();
        let tab = self.tab().id;
        let path = entry.path.clone();
        let name = entry.name.clone();
        el.on_drag(DraggedItems { paths: Default::default() }, move |drag, offset, _, cx: &mut App| {
            let paths = explorer
                .upgrade()
                .map(|e| e.read(cx))
                .filter(|e| e.tab().id == tab && e.tab().selected.contains(&path))
                .map(|e| e.selected_paths())
                .unwrap_or_else(|| vec![path.clone()]);
            let text = if paths.len() == 1 { name.clone() } else { format!("{} items", paths.len()) };
            *drag.paths.borrow_mut() = paths.into();
            cx.new(|_| DragChip { right_of: None, below: false, offset, text })
        })
    }

    fn rename_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let danger = cx.theme().danger;
        let err = self.renaming.as_ref().and_then(|r| r.error.clone());
        v_flex()
            .key_context("RenameBox")
            .flex_1()
            .min_w(px(120.))
            .relative()
            // Keep presses inside the editor (caret moves, selection, its context menu) from reaching the
            // row/list handlers, which would move focus away and commit the rename on blur.
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            // Renaming ends when the editor loses focus, so it always shows as focused.
            .child(fluent_box(Input::new(&self.rename_input).small(), true, cx))
            .when_some(err, |d, e| {
                d.child(
                    deferred(
                        div()
                            .id("rename-error")
                            .absolute()
                            .top(px(26.))
                            .left_0()
                            .max_w(px(360.))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_xs()
                            .bg(danger)
                            .text_color(white())
                            .role(Role::Alert)
                            .child(e),
                    )
                    .with_priority(3),
                )
            })
            .into_any_element()
    }

    fn render_rows(&mut self, range: std::ops::Range<usize>, _window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let grid = self.grid();
        let mut out = Vec::new();
        for row in range {
            let start = row * grid.cols;
            let end = (start + grid.cols).min(self.tab().entries.len());
            if start >= end {
                continue;
            }
            if grid.tiles {
                let cells: Vec<AnyElement> = (start..end).map(|ix| self.tile_cell(ix, grid, cx).into_any_element()).collect();
                out.push(h_flex().id(("grid-row", row)).w_full().h(px(grid.cell_h)).children(cells).into_any_element());
                continue;
            }
            match grid.mode {
                ViewMode::Details => out.push(self.detail_row(start, cx).into_any_element()),
                ViewMode::List => out.push(self.list_line(start, cx).into_any_element()),
                _ => {
                    let cells: Vec<AnyElement> = (start..end).map(|ix| self.icon_cell(ix, grid, cx).into_any_element()).collect();
                    out.push(h_flex().id(("grid-row", row)).w_full().h(px(grid.cell_h)).children(cells).into_any_element());
                }
            }
        }
        out
    }

    fn row_state(&self, ix: usize, cx: &App) -> (std::sync::Arc<Entry>, bool, bool, bool, bool) {
        let t = self.tab();
        let entry = t.entries[ix].clone();
        let selected = t.selected.contains(&entry.path);
        let is_cursor = self.list_focus_visible.get() && t.cursor.as_ref() == Some(&entry.path);
        let renaming = !self.drawing_unfocused && self.renaming.as_ref().is_some_and(|r| r.path == entry.path);
        let dimmed = entry.hidden || self.cut_paths.contains(&entry.path) || entry.drive.as_ref().is_some_and(|d| !d.connected);
        let _ = cx;
        (entry, selected, is_cursor, renaming, dimmed)
    }

    fn detail_row(&mut self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        const HIGHLIGHT_GAP: f32 = 4.;
        const ROW_GROUP: &str = "detail-row";

        let theme = cx.theme();
        let (hover, muted, ring) = (theme.list_hover, theme.muted_foreground, theme.ring);
        let drop_bg = theme.drop_target;
        // Alternating row shade: a faint tint of the text colour works in light and dark themes.
        let stripe = theme.foreground.opacity(0.025);
        let show_ext = cx.global::<Prefs>().show_extensions;
        let cols = self.columns(cx);
        let total = self.tab().entries.len();
        let (entry, selected, is_cursor, renaming, dimmed) = self.row_state(ix, cx);
        let name_cell: AnyElement = if renaming {
            self.rename_box(cx)
        } else {
            h_flex()
                .id(("name", ix))
                .min_w_0()
                .flex_shrink(1.)
                .gap_2()
                .child(self.entry_image(&entry, 16., false, muted))
                .child(div().min_w_0().truncate().child(entry.display_name(show_ext).to_string()))
                .into_any_element()
        };
        let accepts_drop = entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none();
        let content = h_flex()
            .id("detail-row-content")
            .w_full()
            .h(px(ROW_HEIGHT - HIGHLIGHT_GAP))
            .px_2()
            .text_size(explorer_text_size(cx))
            .rounded_md()
            .border_1()
            .border_color(if is_cursor { ring } else { transparent_black() })
            .when(!selected && ix % 2 == 0, |d| d.bg(stripe))
            .when(selected, |d| d.bg(hover))
            .when(!selected, |d| d.group_hover(ROW_GROUP, move |d| d.bg(hover)))
            .when(accepts_drop, |d| {
                d.group_drag_over::<DraggedItems>(ROW_GROUP, move |s| s.bg(drop_bg).border_color(ring))
                    .group_drag_over::<ExternalPaths>(ROW_GROUP, move |s| s.bg(drop_bg).border_color(ring))
            })
            .when(cols.checkbox, |d| {
                d.child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, self.toggle_item_handler(ix, &entry)))
            })
            .child(h_flex().w(px(cols.name)).flex_shrink_0().min_w_0().px_2().when(dimmed, |d| d.opacity(0.55)).child(name_cell).child(div().flex_1()))
            .when_some(cols.folder, |d, w| {
                let f = entry.folder.clone().unwrap_or_default();
                d.child(div().id(("folder", ix)).w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(f))
            })
            .when_some(cols.date, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(entry.modified_text())))
            .when_some(cols.kind, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(entry.kind.clone())))
            .when_some(cols.size, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_right().text_color(muted).child(entry.size_text())))
            .child(div().flex_1());
        // The whole row drags; box selection starts only from the space between / below rows.
        let content = self.drag_source(content, &entry, renaming, cx);
        let row = h_flex()
            .id(("row", ix))
            .group(ROW_GROUP)
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(Self::a11y(&entry)))
            .aria_selected(selected)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(total)
            .w_full()
            .h(px(ROW_HEIGHT))
            .items_center()
            .child(content);
        self.item_events(row, ix, &entry, cx)
            .when(accepts_drop, |d| self.drop_target_styled(d, entry.path.clone(), false, Some(self.tab().id), cx))
    }

    fn list_line(&mut self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, muted, ring) = (theme.list_hover, theme.muted_foreground, theme.ring);
        let show_ext = cx.global::<Prefs>().show_extensions;
        let checkbox = cx.global::<Prefs>().show_checkboxes;
        let total = self.tab().entries.len();
        let (entry, selected, is_cursor, renaming, dimmed) = self.row_state(ix, cx);
        let name: AnyElement = if renaming {
            self.rename_box(cx)
        } else {
            let el = h_flex()
                .id(("name", ix))
                .min_w_0()
                .gap_2()
                .px_1()
                .rounded_sm()
                .when(selected, |d| d.bg(hover))
                .border_1()
                .border_color(if is_cursor { ring } else { transparent_black() })
                .when(!selected, |d| d.hover(move |d| d.bg(hover)))
                .when(dimmed, |d| d.opacity(0.55))
                .child(self.entry_image(&entry, 16., false, muted))
                .child(div().min_w_0().truncate().child(entry.display_name(show_ext).to_string()));
            self.drag_source(el, &entry, renaming, cx).into_any_element()
        };
        let mut row = h_flex()
            .id(("row", ix))
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(Self::a11y(&entry)))
            .aria_selected(selected)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(total)
            .w_full()
            .h(px(24.))
            .px_2()
            .text_size(explorer_text_size(cx))
            .when(checkbox, |d| d.child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, self.toggle_item_handler(ix, &entry))))
            .child(name)
            .child(div().flex_1());
        row = self.item_events(row, ix, &entry, cx);
        if entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none() {
            row = self.drop_target(row, entry.path.clone(), Some(self.tab().id), cx);
        }
        row
    }

    fn icon_cell(&mut self, ix: usize, grid: Grid, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, muted, ring) = (theme.list_hover, theme.muted_foreground, theme.ring);
        let prefs = cx.global::<Prefs>();
        let (show_ext, checkbox, thumbs) = (prefs.show_extensions, prefs.show_checkboxes, prefs.show_thumbnails);
        let total = self.tab().entries.len();
        let (entry, selected, is_cursor, renaming, dimmed) = self.row_state(ix, cx);
        let small = grid.mode == ViewMode::SmallIcons;
        let label: AnyElement = if renaming {
            self.rename_box(cx)
        } else {
            let text = entry.display_name(show_ext).to_string();
            if small {
                div().min_w_0().truncate().child(text).into_any_element()
            } else {
                div().w_full().text_center().line_clamp(2).child(text).into_any_element()
            }
        };
        let image = self.entry_image(&entry, grid.icon, thumbs, muted);
        let inner = if small {
            h_flex().id(("name", ix)).w_full().h_full().px_1().gap_2().child(image).child(label)
        } else {
            v_flex().id(("name", ix)).w_full().h_full().pt_2().px_1().gap_1().items_center().child(image).child(label)
        };
        let inner = inner
            .rounded_md()
            .border_1()
            .border_color(if is_cursor { ring } else { transparent_black() })
            .when(selected, |d| d.bg(hover))
            .when(!selected, |d| d.hover(move |d| d.bg(hover)))
            .when(dimmed, |d| d.opacity(0.55));
        let inner = self.drag_source(inner, &entry, renaming, cx);
        let mut cell = div()
            .id(("row", ix))
            .relative()
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(Self::a11y(&entry)))
            .aria_selected(selected)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(total)
            .w(px(grid.cell_w))
            .h(px(grid.cell_h))
            .flex_shrink_0()
            .p(px(3.))
            .text_size(explorer_text_size(cx))
            .child(inner)
            .when(checkbox, |d| {
                d.child(div().absolute().top(px(6.)).left(px(6.)).child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, self.toggle_item_handler(ix, &entry))))
            });
        cell = self.item_events(cell, ix, &entry, cx);
        if entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none() {
            cell = self.drop_target(cell, entry.path.clone(), Some(self.tab().id), cx);
        }
        cell
    }

    /// A drive tile in This PC: icon, name, usage bar and "free of total".
    fn tile_cell(&mut self, ix: usize, grid: Grid, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, muted, ring, bar_bg, bar_fg, warn) = (theme.list_hover, theme.muted_foreground, theme.ring, theme.secondary, theme.primary, theme.danger);
        let checkbox = cx.global::<Prefs>().show_checkboxes;
        let total = self.tab().entries.len();
        let (entry, selected, is_cursor, _, dimmed) = self.row_state(ix, cx);
        let image = self.entry_image(&entry, grid.icon, false, muted);
        let mut text = v_flex().flex_1().min_w_0().gap_1().child(div().min_w_0().truncate().child(entry.name.clone()));
        if let Some(d) = &entry.drive {
            if let Some(u) = d.usage() {
                text = text.child(
                    div()
                        .w_full()
                        .h(px(14.))
                        .bg(bar_bg)
                        .child(div().h_full().w(relative(u.clamp(0.0, 1.0))).bg(if u > 0.9 { warn } else { bar_fg })),
                );
            }
            text = text.child(div().text_color(muted).truncate().child(d.status_text()));
        } else {
            text = text.child(div().text_color(muted).truncate().child(entry.kind.clone()));
        }
        let inner = h_flex()
            .id(("name", ix))
            .w_full()
            .h_full()
            .px_2()
            .gap_3()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(if is_cursor { ring } else { transparent_black() })
            .when(selected, |d| d.bg(hover))
            .when(!selected, |d| d.hover(move |d| d.bg(hover)))
            .when(dimmed, |d| d.opacity(0.55))
            .child(image)
            .child(text);
        let mut cell = div()
            .id(("row", ix))
            .relative()
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(Self::a11y(&entry)))
            .aria_selected(selected)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(total)
            .w(px(grid.cell_w))
            .h(px(grid.cell_h))
            .flex_shrink_0()
            .p(px(3.))
            .text_size(explorer_text_size(cx))
            .child(inner)
            .when(checkbox, |d| {
                d.child(div().absolute().top(px(6.)).left(px(6.)).child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, self.toggle_item_handler(ix, &entry))))
            });
        cell = self.item_events(cell, ix, &entry, cx);
        if entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) {
            cell = self.drop_target(cell, entry.path.clone(), Some(self.tab().id), cx);
        }
        cell
    }

    fn empty_text(&self) -> String {
        let tab = self.tab();
        if tab.loading && matches!(tab.location, Location::Search { .. }) {
            return "Searching… no results yet.".into();
        }
        if !tab.filter.is_empty() {
            return if matches!(tab.location, Location::Search { .. }) {
                "No search results match the filter.".into()
            } else {
                "No items in this folder match the filter. Press Enter in the filter box to search subfolders too.".into()
            };
        }
        match &tab.location {
            Location::Search { root, query } => match tab.search.as_ref().map(|i| i.state) {
                Some(SearchState::Stopped) => "The search was stopped before anything was found. Use “Search again” to continue.".into(),
                _ => {
                    let skipped = tab.search.as_ref().map(|i| i.skipped_count).unwrap_or(0);
                    let extra = if skipped > 0 { format!(" {skipped} folder(s) couldn't be read, so there may be matches there.") } else { String::new() };
                    format!("No results for “{query}” in {}.{extra}", root.display())
                }
            },
            Location::Server(_) => "No shared folders are visible on this server (administrative $ shares are hidden).".into(),
            Location::RecycleBin => "The Recycle Bin is empty.".into(),
            _ if tab.partial => "Loading was stopped before any items were read. Press F5 to try again.".into(),
            _ => "This folder is empty.".into(),
        }
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, sel_bg, primary) = (theme.muted_foreground, theme.danger, theme.list_active, theme.primary);
        let live = !self.drawing_unfocused;
        self.list_focus_visible.set(live && window.last_input_was_keyboard() && self.list_focus.contains_focused(window, cx));
        let grid = self.grid();
        let ai = self.active;
        let pane = self.layout.pane_of(self.tabs[ai].id).unwrap_or(self.layout.focused);
        self.tabs[ai].cols = grid.cols;
        // Where the name column ends in Details (box selection starts past the name text).
        let cols = self.columns(cx);
        self.name_end.set(PAD_X + 8. + if cols.checkbox { 20. } else { 0. } + cols.name);
        self.name_start.set(PAD_X + 8. + if cols.checkbox && grid.mode == ViewMode::Details { 20. } else { 0. } + if grid.mode == ViewMode::List && cols.checkbox { 20. } else { 0. });
        let tab = self.tab();
        let count = tab.entries.len();
        let dir = tab.location.dir().map(Path::to_path_buf);
        let bounds_cell = self.list_bounds.clone();
        let label = format!("Files in {}, {} view", tab.location.title(), tab.mode.label());

        let body: AnyElement = if let Some(err) = &tab.error {
            let is_session_dir = matches!(tab.location, Location::Dir(_));
            v_flex()
                .id("list-error")
                .p_6()
                .gap_3()
                .role(Role::Alert)
                .child(h_flex().gap_2().text_color(danger).child(icon("icons/triangle-alert.svg").small()).child(div().whitespace_normal().child(err.clone())))
                .child(
                    h_flex()
                        .gap_2()
                        .child(self.button("err-retry", Some("icons/refresh-cw.svg"), Some("Try again"), "Try again", true, cx, |this, _, w, cx| this.refresh(&Refresh, w, cx)))
                        .child(self.button("err-up", Some("icons/arrow-up.svg"), Some("Go up"), "Go to the parent folder", tab.location.parent().is_some(), cx, |this, _, w, cx| this.go_up(&Up, w, cx)))
                        .child(self.button("err-pc", Some("icons/monitor.svg"), Some("This PC"), "Open This PC", true, cx, |this, _, w, cx| this.navigate(Location::ThisPc, w, cx)))
                        .when(is_session_dir && self.tabs.len() > 1, |d| {
                            d.child(self.button("err-close", Some("icons/x.svg"), Some("Close tab"), "Close this tab", true, cx, |this, _, w, cx| {
                                let ix = this.active;
                                this.close_tab_at(ix, w, cx)
                            }))
                        }),
                )
                .into_any_element()
        } else if count == 0 {
            div()
                .when(!tab.loading || matches!(tab.location, Location::Search { .. }), |d| {
                    d.w_full().p_6().text_center().text_sm().text_color(muted).whitespace_normal().child(self.empty_text())
                })
                .into_any_element()
        } else {
            let scroll = tab.scroll.clone();
            let rows = grid.rows(count);
            let marquee = self.marquee.as_ref().filter(|m| m.active && live).map(|m| m.rect());
            let offset_y = tab.scroll_offset().y;
            div()
                .relative()
                .size_full()
                .child(
                    // Rows are drawn after `render` returns, so they switch to their pane again.
                    uniform_list("files", rows, cx.processor(move |this, range, window, cx| this.in_pane(pane, |this| this.render_rows(range, window, cx))))
                        .size_full()
                        .px(px(PAD_X))
                        .py(px(PAD_Y))
                        .track_scroll(&scroll),
                )
                .child(Scrollbar::vertical(&scroll).mode(ScrollbarMode::Always))
                .when_some(marquee, |d, r| {
                    d.child(
                        div()
                            .absolute()
                            .left(r.origin.x)
                            .top(r.origin.y + offset_y)
                            .w(r.size.width)
                            .h(r.size.height)
                            .bg(sel_bg.opacity(0.35))
                            .border_1()
                            .border_color(primary),
                    )
                })
                .into_any_element()
        };

        let weak = cx.entity().downgrade();
        // This pane's tab: a press here acts only once it's the focused one (the press focuses
        // the pane first, except with a menu or dialog open), never on another pane's tab.
        let list_tab = self.tab().id;
        let list = div()
            .id("file-list")
            .when(live, |d| d.key_context(LIST_CONTEXT).track_focus(&self.list_focus))
            .role(Role::ListBox)
            .aria_label(SharedString::from(label))
            .relative()
            .flex_1()
            .min_h_0()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| this.type_to_select(ev, window, cx)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                if this.tab().id == list_tab {
                    this.click_background(ev, window, cx)
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    if this.tab().id == list_tab && this.marquee_allowed() && this.renaming.is_none() {
                        window.focus(&this.list_focus, cx);
                        this.begin_marquee(ev.position, ev.modifiers.control || ev.modifiers.shift);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.marquee.is_some() {
                    if cx.has_active_drag() || ev.pressed_button != Some(MouseButton::Left) {
                        this.marquee = None;
                    } else {
                        this.update_marquee(ev.position, cx);
                    }
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_marquee(cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    if this.tab().id != list_tab {
                        return;
                    }
                    window.focus(&this.list_focus, cx);
                    this.context_click(ev.position, ev.modifiers.control, ev.modifiers.shift, window, cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _, _| bounds_cell.set(bounds),
                    move |bounds, _, window, _| {
                        // Ctrl+wheel changes the view; it's taken before the list scrolls.
                        let weak = weak.clone();
                        window.on_mouse_event(move |ev: &ScrollEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture && ev.modifiers.control && !ev.modifiers.shift && bounds.contains(&ev.position) {
                                let delta = ev.delta;
                                let _ = weak.update(cx, |this, cx| {
                                    // Over another pane: it changes that pane's view.
                                    this.focus_pane(pane, window, cx);
                                    this.ctrl_wheel(delta, cx)
                                });
                                cx.stop_propagation();
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(body);
        match dir {
            Some(d) => {
                let tab = self.tab().id;
                self.drop_target_styled(list, d, false, Some(tab), cx)
            }
            None => list,
        }
    }

    // ---- operation cards ---------------------------------------------------------------------

    /// The floating operation cards, bottom-right over the files: they never take layout
    /// space. Finished cards sit above the running ones; more than two running operations
    /// fold into one summary card unless expanded.
    fn render_ops_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.ops_minimized || (self.ops.is_empty() && self.op_cards.is_empty()) {
            return None;
        }
        let overlay = self.ops_overlay.clone();
        let many = self.ops.len() > 2;
        let mut cards: Vec<AnyElement> = Vec::new();
        if many && self.ops_expanded {
            cards.push(self.render_stack_header(cx));
        }
        cards.extend(self.op_cards.iter().map(|c| self.render_done_card(c, cx)));
        if many && !self.ops_expanded {
            cards.push(self.render_summary_card(cx));
        } else {
            cards.extend(self.ops.iter().map(|e| self.render_op_card(e, cx)));
        }
        Some(
            v_flex()
                .id("op-cards")
                .role(Role::Region)
                .aria_label("File operations")
                .absolute()
                // Clear of the status line under the files.
                .bottom(px(38.))
                .right(px(12.))
                .w(px(320.))
                .gap_2()
                .justify_end()
                .child(canvas(move |b, _, _| overlay.set(Some(b)), |_, _, _, _| {}).absolute().size_full())
                .children(cards)
                .into_any_element(),
        )
    }

    /// One card's frame. `edge`: a warning / error colour for its border and top line.
    fn card_frame(&self, id: impl Into<ElementId>, edge: Option<Hsla>, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (bg, border) = (theme.popover, theme.border);
        v_flex()
            .id(id.into())
            .relative()
            .w_full()
            .pt(px(11.))
            .pb(px(11.))
            .pl(px(13.))
            .pr(px(12.))
            .gap(px(7.))
            .rounded(px(8.))
            .bg(bg)
            .border_1()
            .border_color(edge.map(|c| c.opacity(0.6)).unwrap_or(border))
            // A thicker top edge for warnings / errors. As a border (not a child bar) it follows
            // the rounded corners: GPUI doesn't clip children to them.
            .when(edge.is_some(), |d| d.border_t_2())
            .shadow_lg()
            .overflow_hidden()
            .text_sm()
            .occlude()
    }

    /// Icon, bold title and the card's small buttons.
    fn card_head(&self, icon_path: &'static str, icon_color: Hsla, title: String, actions: Vec<AnyElement>) -> Div {
        h_flex()
            .gap_2()
            .min_w_0()
            .child(icon(icon_path).small().flex_shrink_0().text_color(icon_color))
            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(h_flex().gap_0p5().flex_shrink_0().mr(px(-3.)).children(actions))
    }

    fn card_icon_button(
        &self,
        id: impl Into<ElementId>,
        icon_path: &'static str,
        a11y: &str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        self.button(id, Some(icon_path), None, a11y, true, cx, move |this, ev, w, cx| {
            cx.stop_propagation();
            on_click(this, ev, w, cx);
            // The card may be gone: keys go back to the files.
            w.focus(&this.list_focus, cx);
        })
        .h(px(24.))
        .w(px(24.))
        .px_0()
        .justify_center()
        .into_any_element()
    }

    /// A text button on a card. `tone`: tinted (Replace, Retry); None: plain.
    fn card_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        tone: Option<Hsla>,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (bg, edge, fg, ring) = match tone {
            Some(c) => (c.opacity(0.16), c.opacity(0.45), c, theme.ring),
            None => (theme.secondary, theme.foreground.opacity(0.14), theme.foreground, theme.ring),
        };
        h_flex()
            .id(id.into())
            .role(Role::Button)
            .aria_label(SharedString::from(label.to_string()))
            .focusable()
            .tab_stop(true)
            .flex_shrink_0()
            .h(px(25.))
            .px(px(10.))
            .justify_center()
            .rounded(px(4.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .cursor_pointer()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(edge)
            .focus_visible(move |s| s.border_color(ring))
            .hover(|d| d.opacity(0.85))
            .on_click(cx.listener(move |this, ev, w, cx| {
                cx.stop_propagation();
                on_click(this, ev, w, cx);
                // The card may be gone: keys go back to the files (unless a dialog opened).
                if this.modal.is_none() {
                    w.focus(&this.list_focus, cx);
                }
            }))
            .child(label.to_string())
    }

    fn card_bar(fraction: f32, track: Hsla, fill: Hsla) -> Div {
        div().h(px(4.)).w_full().flex_shrink_0().rounded(px(2.)).bg(track).overflow_hidden().child(div().h_full().rounded(px(2.)).bg(fill).w(relative(fraction.clamp(0., 1.))))
    }

    /// A running operation, or the conflict it waits on.
    fn render_op_card(&self, e: &OpEntry, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, fg, track, warning) = (theme.muted_foreground, theme.foreground, theme.foreground.opacity(0.1), theme.warning);
        let (box_bg, box_border, check_ring) = (theme.background, theme.border, theme.ring);
        let accent = accent_color(cx);
        let id = e.op.id;
        let s = &e.status;
        let fraction = if s.preparing { 0.02 } else { s.fraction().max(0.02) };
        let percent = (s.fraction() * 100.0) as u32;
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let title = op_title(e.op.kind, &e.op.sources);
        let context = op_context(e.op.kind, &e.op.sources, e.op.dest.as_deref(), home.as_deref());
        let actions = |this: &Self, cx: &mut Context<Self>| {
            vec![
                this.card_icon_button(("op-min", id as usize), "icons/minus.svg", "Minimize to the status bar", cx, |this, _, _, cx| this.set_ops_minimized(true, cx)),
                this.card_icon_button(("op-cancel", id as usize), "icons/x.svg", "Cancel this operation", cx, move |this, _, _, cx| this.cancel_op(id, cx)),
            ]
        };
        if let Some(c) = &s.conflict {
            let name = c.target.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let size = |size: Option<u64>, is_dir: bool| match size {
                None if is_dir => "Folder".to_string(),
                None => "\u{2014}".to_string(),
                Some(n) => fs::format_size(n),
            };
            let line = |label: &str, (sz, time): (Option<u64>, Option<std::time::SystemTime>), other: Option<std::time::SystemTime>, is_dir: bool| {
                let newer = matches!((time, other), (Some(t), Some(o)) if t > o);
                let when = time.map(|t| format!(" \u{b7} {}{}", fs::format_time(t), if newer { " (newer)" } else { "" })).unwrap_or_default();
                h_flex().text_xs().text_color(muted).child(div().min_w_0().truncate().child(format!("{label}: {}{when}", size(sz, is_dir))))
            };
            let all = e.apply_all;
            let first_conflict = self.ops.iter().find(|e| e.status.conflict.is_some()).map(|e| e.op.id) == Some(id);
            return self
                .card_frame(("op", id as usize), Some(warning), cx)
                .role(Role::Group)
                .aria_label(SharedString::from(format!("{title}: an item named {name} already exists. Choose Replace, Skip or Keep both.")))
                .child(self.card_head("icons/triangle-alert.svg", warning, "File already exists".into(), actions(self, cx)))
                .child(div().mt(px(-3.)).text_xs().text_color(muted).truncate().child(context))
                .child(Self::card_bar(fraction, track, warning))
                .child(
                    v_flex()
                        .gap(px(3.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(5.))
                        .bg(box_bg)
                        .border_1()
                        .border_color(box_border)
                        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(fg).truncate().child(name.clone()))
                        .child(line("Incoming", c.source_stat, c.target_stat.1, c.source_is_dir))
                        .child(line("Already there", c.target_stat, c.source_stat.1, c.target_is_dir)),
                )
                .when(c.source_is_dir && c.target_is_dir, |d| {
                    d.child(div().text_xs().text_color(muted).whitespace_normal().child("Replace merges the folders; files with the same names inside are overwritten."))
                })
                .when(c.more_items, |d| {
                    d.child(
                        h_flex()
                            .id(("op-all", id as usize))
                            .role(Role::CheckBox)
                            .aria_toggled(if all { Toggled::True } else { Toggled::False })
                            .aria_label("Apply to all remaining conflicts")
                            .focusable()
                            .tab_stop(true)
                            .gap(px(7.))
                            .text_xs()
                            .cursor_pointer()
                            .rounded(px(3.))
                            .border_1()
                            .border_color(transparent_black())
                            .focus_visible(move |s| s.border_color(check_ring))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_conflict_apply_all(id, cx)))
                            .child(icon(if all { "icons/square-check.svg" } else { "icons/square.svg" }).small().text_color(if all { warning } else { muted }))
                            .child("Apply to all"),
                    )
                })
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(self.card_button(("op-replace", id as usize), "Replace", Some(warning), cx, move |this, _, _, cx| this.answer_conflict(id, Resolution::Replace, cx)).flex_1())
                        .child(self.card_button(("op-skip", id as usize), "Skip", None, cx, move |this, _, _, cx| this.answer_conflict(id, Resolution::Skip, cx)).flex_1())
                        .child(
                            self.card_button(("op-keep", id as usize), "Keep both", None, cx, move |this, _, _, cx| this.answer_conflict(id, Resolution::KeepBoth, cx))
                                .flex_1()
                                // The default choice gets keyboard focus when the conflict appears.
                                .when(first_conflict, |d| d.track_focus(&self.conflict_focus)),
                        ),
                )
                .into_any_element();
        }
        let left = if s.preparing { "Calculating size\u{2026}".to_string() } else { s.current.clone() };
        let right = format!("{} of {} \u{b7} {percent}%", s.done_items, s.total_items);
        // Speed and time left for copies and moves that measure bytes, beside the context.
        let speed = (s.total_bytes > 0 && !s.preparing && matches!(e.op.kind, crate::ops::Kind::Copy | crate::ops::Kind::Move)).then(|| {
            let secs = e.started.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.);
            let rate = if secs >= 1.5 && s.done_bytes > 0 { format!("{}/s", fs::format_size((s.done_bytes as f64 / secs) as u64)) } else { String::new() };
            let left = time_left(e.started, s.done_bytes, s.total_bytes);
            if rate.is_empty() { left.trim_start_matches(" \u{b7} ").to_string() } else { format!("{rate}{left}") }
        });
        let body = Self::card_body(context.clone(), speed, fraction, track, accent, div().flex_1().min_w_0().truncate().child(left.clone()).into_any_element(), div().flex_shrink_0().child(right).into_any_element(), muted);
        self.card_frame(("op", id as usize), None, cx)
            .role(Role::ProgressIndicator)
            .aria_label(SharedString::from(format!("{title}, {context}: {percent}%. {left}")))
            .aria_numeric_value(percent as f64)
            .child(self.card_head("icons/loader-circle.svg", fg, title, actions(self, cx)))
            .children(body)
            .into_any_element()
    }

    /// The rows under a card's title, shared by running and finished cards so a card keeps
    /// its height from start to finish and the stack never shifts: context (with an
    /// optional right part), progress bar, then a fixed-height bottom row.
    #[allow(clippy::too_many_arguments)]
    fn card_body(context: String, context_right: Option<String>, fraction: f32, track: Hsla, bar: Hsla, bottom_left: AnyElement, bottom_right: AnyElement, muted: Hsla) -> [AnyElement; 3] {
        [
            h_flex()
                .mt(px(-3.))
                .h(px(16.))
                .flex_shrink_0()
                .gap_2()
                .text_xs()
                .text_color(muted)
                .child(div().flex_1().min_w_0().truncate().child(context))
                .children(context_right.map(|r| div().flex_shrink_0().text_color(muted.opacity(0.8)).child(r)))
                .into_any_element(),
            Self::card_bar(fraction, track, bar).into_any_element(),
            h_flex()
                .h(px(20.))
                .flex_shrink_0()
                .gap(px(10.))
                .text_xs()
                .text_color(muted)
                .child(bottom_left)
                .child(bottom_right)
                .into_any_element(),
        ]
    }

    /// A finished operation: done (with Undo), cancelled, undone, or failed items.
    fn render_done_card(&self, c: &OpCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, fg, track, success, danger) = (theme.muted_foreground, theme.foreground, theme.foreground.opacity(0.1), theme.success, theme.danger);
        let (box_bg, box_border) = (theme.background, theme.border);
        let id = c.id;
        let dismiss = self.card_icon_button(("card-x", id as usize), "icons/x.svg", "Dismiss", cx, move |this, _, _, cx| this.dismiss_card(id, cx));
        let frame = self
            .card_frame(("card", id as usize), if matches!(c.state, CardState::Problem { .. }) { Some(danger) } else { None }, cx)
            .role(Role::Status)
            .aria_label(SharedString::from(format!("{}. {}", c.title, c.note)))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| this.hover_card(id, *hovered, cx)));
        let note = |text: String| div().flex_1().min_w_0().truncate().child(text).into_any_element();
        let el = match &c.state {
            CardState::Done => {
                let undo = match self.card_can_undo(c) {
                    true => self.card_button(("card-undo", id as usize), "Undo", None, cx, move |this, _, w, cx| this.undo_card(id, w, cx)).h(px(20.)).into_any_element(),
                    false => div().into_any_element(),
                };
                frame
                    .child(self.card_head("icons/circle-check.svg", success, c.title.clone(), vec![dismiss]))
                    .children(Self::card_body(c.context.clone(), None, 1.0, track, success, note(c.note.clone()), undo, muted))
            }
            CardState::Cancelled => frame
                .child(self.card_head("icons/ban.svg", muted, c.title.clone(), vec![dismiss]))
                .children(Self::card_body(c.context.clone(), None, c.fraction, track, muted, note(c.note.clone()), div().into_any_element(), muted)),
            CardState::Undone => frame
                .child(self.card_head("icons/undo-2.svg", muted, c.title.clone(), vec![dismiss]))
                .children(Self::card_body(c.context.clone(), None, 1.0, track, muted, note(c.note.clone()), div().into_any_element(), muted)),
            CardState::Problem { expanded } => {
                let expanded = *expanded;
                let n = c.problems.len();
                const SHOWN: usize = 6;
                let toggle = h_flex()
                    .id(("card-more", id as usize))
                    .role(Role::Button)
                    .aria_label(if expanded { "Hide details" } else { "Show the failed items" })
                    .focusable()
                    .tab_stop(true)
                    .gap_1()
                    .py(px(2.))
                    .text_xs()
                    .text_color(danger.opacity(0.85))
                    .cursor_pointer()
                    .hover(move |d| d.text_color(danger))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_card_details(id, cx)))
                    .child(icon(if expanded { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" }).xsmall())
                    .child(if expanded { "Hide details".to_string() } else { format!("View {} failed {}", n, if n == 1 { "item" } else { "items" }) });
                let list = expanded.then(|| {
                    v_flex()
                        .gap(px(5.))
                        .px_2()
                        .py(px(6.))
                        .rounded(px(5.))
                        .bg(box_bg)
                        .border_1()
                        .border_color(box_border)
                        .text_xs()
                        .children(c.problems.iter().take(SHOWN).map(|(name, why)| {
                            v_flex().gap(px(1.)).child(div().text_color(fg).truncate().child(name.clone())).child(div().text_color(muted).whitespace_normal().child(why.clone()))
                        }))
                        .when(n > SHOWN, |d| {
                            d.child(
                                div()
                                    .id(("card-all", id as usize))
                                    .role(Role::Link)
                                    .focusable()
                                    .tab_stop(true)
                                    .text_color(muted)
                                    .cursor_pointer()
                                    .hover(move |d| d.text_color(fg))
                                    .on_click(cx.listener(move |this, _, w, cx| this.card_details(id, w, cx)))
                                    .child(format!("and {} more \u{2014} show all", n - SHOWN)),
                            )
                        })
                });
                frame
                    .child(self.card_head("icons/circle-alert.svg", danger, c.title.clone(), vec![dismiss]))
                    .child(div().mt(px(-3.)).text_xs().text_color(muted).truncate().child(c.note.clone()))
                    .child(Self::card_bar(1.0, track, danger))
                    .child(toggle)
                    .children(list)
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .when(c.retryable > 0, |d| {
                                d.child(
                                    self.card_button(("card-retry", id as usize), &format!("Retry {}", crate::explorer::items_text(c.retryable)), Some(danger), cx, move |this, _, w, cx| this.retry_card(id, w, cx))
                                        .flex_1(),
                                )
                            })
                            .child(self.card_button(("card-dismiss", id as usize), "Dismiss", None, cx, move |this, _, _, cx| this.dismiss_card(id, cx)).flex_1()),
                    )
            }
        };
        // The fade-out countdown along the bottom edge (grey while paused by hovering).
        // Drawn as the bottom border of a card-high box with the card's rounding, so it bends
        // with the bottom-left corner (and the right one while it's still full).
        let countdown = c.left.map(|left| {
            let share = (left.as_secs_f32() / c.ttl.as_secs_f32().max(0.001)).clamp(0., 1.);
            let color = if c.hovered { muted.opacity(0.7) } else { success.opacity(0.55) };
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(relative(share))
                .rounded_bl(px(7.))
                .when(share > 0.98, |d| d.rounded_br(px(7.)))
                .border_b_2()
                .border_color(color)
        });
        // Fade over the last 300 ms.
        let opacity = c.left.map(|l| (l.as_secs_f32() / 0.3).clamp(0., 1.)).unwrap_or(1.);
        el.children(countdown).opacity(opacity).into_any_element()
    }

    /// More than two running operations, folded into one card (click to expand).
    fn render_summary_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, track, hover, chip, warning) = (theme.muted_foreground, theme.foreground.opacity(0.1), theme.list_hover, theme.secondary, theme.warning);
        let accent = accent_color(cx);
        let n = self.ops.len();
        let fraction = self.ops.iter().map(|e| e.status.fraction()).sum::<f32>() / n.max(1) as f32;
        let percent = (fraction * 100.) as u32;
        let list = self.ops.iter().map(|e| format!("{} {}", if e.op.kind == crate::ops::Kind::Undo { "Undoing" } else { e.op.kind.verb() }, e.op.sources.len())).collect::<Vec<_>>().join(" \u{b7} ");
        let waiting = self.ops.iter().any(|e| e.status.conflict.is_some());
        self.card_frame("op-summary", None, cx)
            .role(Role::Button)
            .aria_label(SharedString::from(format!("{n} operations, {percent}%. Show them one by one.")))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .hover(move |d| d.bg(hover))
            .on_click(cx.listener(|this, _, _, cx| this.set_ops_expanded(true, cx)))
            .child(self.card_head(
                "icons/layers.svg",
                accent,
                format!("{n} operations \u{b7} {percent}%"),
                vec![
                    self.card_icon_button("ops-expand", "icons/chevron-up.svg", "Show the operations one by one", cx, |this, _, _, cx| this.set_ops_expanded(true, cx)),
                    self.card_icon_button("ops-min", "icons/minus.svg", "Minimize to the status bar", cx, |this, _, _, cx| this.set_ops_minimized(true, cx)),
                ],
            ))
            .child(Self::card_bar(fraction.max(0.02), track, if waiting { warning } else { accent }))
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_1().min_w_0().truncate().child(list))
                    .child(div().flex_shrink_0().px(px(6.)).py(px(1.)).rounded(px(3.)).bg(chip).child("Expand")),
            )
            .into_any_element()
    }

    /// Above the expanded stack: "4 operations running · Collapse".
    fn render_stack_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (bg, border, muted) = (theme.popover, theme.border, theme.muted_foreground);
        h_flex()
            .id("ops-header")
            .self_end()
            .gap(px(6.))
            .pl(px(10.))
            .pr(px(4.))
            .py(px(3.))
            .rounded(px(6.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow_md()
            .occlude()
            .text_xs()
            .text_color(muted)
            .child(format!("{} operations running", self.ops.len()))
            .child(self.card_button("ops-collapse", "Collapse", None, cx, |this, _, _, cx| this.set_ops_expanded(false, cx)).h(px(20.)).px(px(6.)))
            .into_any_element()
    }

    /// The minimized cards as a chip in the focused pane's status line (click to restore).
    fn render_ops_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.ops_minimized || self.drawing_unfocused || (self.ops.is_empty() && self.op_cards.is_empty()) {
            return None;
        }
        let theme = cx.theme();
        let (warning, danger, success, fg, track) = (theme.warning, theme.danger, theme.success, theme.foreground, theme.foreground.opacity(0.18));
        let accent = accent_color(cx);
        let errors = self.op_cards.iter().any(|c| matches!(c.state, CardState::Problem { .. }));
        let conflict = self.ops.iter().find(|e| e.status.conflict.is_some());
        let n = self.ops.len();
        let avg = self.ops.iter().map(|e| e.status.fraction()).sum::<f32>() / n.max(1) as f32;
        let (fraction, label, tone) = if errors {
            (0.75, "Attention \u{b7} Error".to_string(), Some(danger))
        } else if let Some(e) = conflict {
            let f = e.status.fraction();
            (f, format!("Conflict \u{b7} {}%", (f * 100.) as u32), Some(warning))
        } else if n == 1 {
            (avg, format!("{}%", (avg * 100.) as u32), None)
        } else if n > 1 {
            (avg, format!("{n} ops \u{b7} {}%", (avg * 100.) as u32), None)
        } else {
            (1.0, "Done".to_string(), Some(success))
        };
        let ring_color = tone.unwrap_or(accent);
        let (bg, edge, text) = match tone {
            Some(c) => (c.opacity(0.12), c.opacity(0.5), c),
            None => (theme.secondary, theme.foreground.opacity(0.14), fg),
        };
        let ring = theme.ring;
        Some(
            h_flex()
                .id("ops-chip")
                .role(Role::Button)
                .aria_label(SharedString::from(format!("File operations: {label}. Show the operation cards.")))
                .focusable()
                .tab_stop(true)
                .h(px(19.))
                .pl(px(5.))
                .pr(px(7.))
                .gap(px(5.))
                .flex_shrink_0()
                .rounded(px(4.))
                .bg(bg)
                .border_1()
                .border_color(edge)
                .text_color(text)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .focus_visible(move |s| s.border_color(ring))
                .hover(|d| d.opacity(0.85))
                .on_click(cx.listener(|this, _, _, cx| this.set_ops_minimized(false, cx)))
                .tooltip(tip("Show the operation cards"))
                .child(progress_ring(fraction, track, ring_color))
                .child(label)
                .into_any_element(),
        )
    }

    /// The cue in a pane's status line while an operation works on its tab: a thin progress
    /// line along the top and a short label on the right.
    fn render_pane_cue(&self, cx: &mut Context<Self>) -> (Option<AnyElement>, Option<AnyElement>) {
        let tab = self.tab().id;
        let theme = cx.theme();
        let (muted, warning, danger) = (theme.muted_foreground, theme.warning, theme.danger);
        let accent = accent_color(cx);
        let running: Vec<&OpEntry> = self.ops.iter().filter(|e| e.receiver == Some(tab)).collect();
        let errors: usize = self.op_cards.iter().filter(|c| c.receiver == Some(tab) && matches!(c.state, CardState::Problem { .. })).map(|c| c.problems.len()).sum();
        let (fraction, color, label, spin) = if errors > 0 {
            (1.0, danger, format!("{errors} error{}", if errors == 1 { "" } else { "s" }), false)
        } else if let Some(e) = running.iter().find(|e| e.status.conflict.is_some()) {
            (e.status.fraction().max(0.12), warning, "Conflict paused".to_string(), false)
        } else if !running.is_empty() {
            let f = running.iter().map(|e| e.status.fraction()).sum::<f32>() / running.len() as f32;
            let label = match running.as_slice() {
                [one] => format!("{}\u{2026}", op_title(one.op.kind, &one.op.sources)),
                many => format!("{} active ops\u{2026}", many.len()),
            };
            (f.max(0.04), accent, label, true)
        } else {
            return (None, None);
        };
        let line = div().absolute().top_0().left_0().h(px(2.)).w(relative(fraction.clamp(0., 1.))).bg(color).into_any_element();
        let text_color = if spin { muted } else { color };
        let label = h_flex()
            .flex_shrink_0()
            .gap(px(5.))
            .text_color(text_color)
            .map(|d| {
                if spin {
                    d.child(
                        svg()
                            .path("icons/loader-circle.svg")
                            .size(px(11.))
                            .flex_shrink_0()
                            .text_color(accent)
                            .with_animation(("op-cue-spin", tab as usize), Animation::new(std::time::Duration::from_millis(750)).repeat(), |s, t| {
                                s.with_transformation(Transformation::rotate(percentage(t)))
                            }),
                    )
                } else {
                    d.child(div().size(px(6.)).rounded_full().bg(color))
                }
            })
            .child(label)
            .into_any_element();
        (Some(line), Some(label))
    }

    fn render_status(&self, announcer: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.tab();
        let theme = cx.theme();
        let n = tab.entries.len();
        let mut text = if tab.location == Location::Settings
            || (n == 0 && tab.all.is_empty() && tab.loading && !matches!(tab.location, Location::Search { .. }))
        {
            String::new()
        } else {
            format!("{n} item{}", if n == 1 { "" } else { "s" })
        };
        if n != tab.all.len() {
            text = format!("{n} of {} items shown (filtered)", tab.all.len());
        }
        if let Some(sel) = &self.render_selection().summary {
            text.push_str(&format!("   ·   {sel}"));
        }
        let (muted, border) = (theme.muted_foreground, theme.border);
        let (cue_line, cue_label) = self.render_pane_cue(cx);
        let chip = self.render_ops_chip(cx);
        h_flex()
            .relative()
            .h(px(26.))
            .px_4()
            .gap_4()
            .flex_shrink_0()
            .text_xs()
            .text_color(muted)
            .border_t_1()
            .border_color(border)
            .children(cue_line)
            .child(div().flex_shrink(1.).min_w_0().truncate().child(text))
            .children(chip)
            // Screen-reader only: kept in the accessibility tree but not drawn.
            .map(|d| {
                if announcer {
                    d.child(LiveRegion::new("announcer", self.announcement.clone()).flex_1().min_w_0().truncate().text_color(muted.opacity(0.)))
                } else {
                    d.child(div().flex_1())
                }
            })
            .children(cue_label)
    }

    // ---- preview & details panes ---------------------------------------------------------------

    fn render_side_pane(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prefs = cx.global::<Prefs>();
        let preview_pane = prefs.preview_pane;
        if !preview_pane && !prefs.details_pane {
            return None;
        }
        let theme = cx.theme();
        let border = theme.border;
        let width = prefs.pane_width.clamp(220., 640.);
        let body = if preview_pane {
            self.render_preview_body(false, self.scale.get(), cx)
        } else {
            self.details_body(&self.render_selection().entries, cx)
        };
        let title = if preview_pane { "Preview" } else { "Details" };
        Some(
            v_flex()
                .id("side-pane")
                .role(Role::Region)
                .aria_label(title)
                .w(px(width))
                .h_full()
                .flex_shrink_0()
                .p_3()
                .gap_2()
                .border_l_1()
                .border_color(border)
                .overflow_hidden()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(self.button("pane-close", Some("icons/x.svg"), None, if preview_pane { "Hide preview (Alt+P)" } else { "Hide details (Alt+Shift+P)" }, true, cx, |this, _, w, cx| {
                            if cx.global::<Prefs>().preview_pane {
                                this.toggle_preview(&TogglePreview, w, cx)
                            } else {
                                this.toggle_details_pane(&ToggleDetailsPane, w, cx)
                            }
                        })),
                )
                .child(div().flex_1().min_h_0().overflow_hidden().child(body))
                .into_any_element(),
        )
    }

    /// The preview for the pane (`peek` false) or Peek. `scale` is the window's device scale.
    fn render_preview_body(&self, peek: bool, scale: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, fg) = (theme.muted_foreground, theme.foreground);
        let Some(preview) = &self.preview else {
            let count = self.tab().selected.len();
            let message = if count > 1 {
                format!("{count} items selected. Select one file to preview it.")
            } else {
                "Select a file to preview it.".into()
            };
            return div().text_sm().text_color(muted).whitespace_normal().child(message).into_any_element();
        };
        let entry = &preview.entry;
        let loading = || div().id("preview-loading").role(Role::Status).aria_label("Loading preview").text_sm().text_color(muted).child("Loading preview…").into_any_element();
        let list_scroll = if peek { &self.peek_list_scroll } else { &self.pane_list_scroll };
        match &preview.content {
            PreviewContent::Loading | PreviewContent::PdfFound => loading(),
            PreviewContent::Message(message) => div().id("preview-message").role(Role::Status).aria_label(SharedString::from(message.clone())).text_sm().text_color(muted).whitespace_normal().child(message.clone()).into_any_element(),
            PreviewContent::ImagePending { dimensions } => {
                // The shell's (usually cached) thumbnail while the full image decodes: the large
                // one, with the small one (fetched first) until it arrives.
                let thumb = icons::thumb_source(entry).and_then(|t| {
                    let mut icons = self.icons.borrow_mut();
                    let large = icons.get_urgent(t.clone(), icons::PREVIEW_THUMB_PX);
                    let small = icons.get_urgent(t, 256);
                    large.or(small)
                });
                match thumb {
                    // Peek draws it exactly where the decoded image will go, so the swap only sharpens.
                    Some(image) if peek => {
                        let dimensions = dimensions.unwrap_or_else(|| {
                            let size = image.size(0);
                            (size.width.0.max(1) as u32, size.height.0.max(1) as u32)
                        });
                        self.render_peek_image(image, dimensions, false, false, scale, cx)
                    }
                    Some(image) => div().id("preview-image").role(Role::Image).aria_label("Image preview (loading full image)").size_full()
                        .child(img(image).size_full().object_fit(ObjectFit::Contain)).into_any_element(),
                    None if peek => div().size_full().p_3().child(loading()).into_any_element(),
                    None => loading(),
                }
            }
            PreviewContent::Image { image, dimensions, alpha, full, .. } if peek => self.render_peek_image(image.clone(), *dimensions, *alpha, *full, scale, cx),
            PreviewContent::Image { image, alpha, .. } => div()
                .id("preview-image")
                .role(Role::Image)
                .aria_label("Image preview")
                .size_full()
                .relative()
                .when(*alpha, |d| d.child(checkerboard((0., 0.), (f32::MAX, f32::MAX))))
                .child(img(image.clone()).size_full().object_fit(ObjectFit::Contain))
                .into_any_element(),
            PreviewContent::Thumbnail | PreviewContent::Media(_) => {
                let playable = matches!(preview.content, PreviewContent::Media(_));
                let thumb = icons::thumb_source(entry);
                let dev = icons::bucket(256. * scale);
                // Audio files show their album art.
                let image = thumb.clone().and_then(|t| self.icons.borrow_mut().get_urgent(t, dev));
                let failed = thumb.as_ref().is_some_and(|t| self.icons.borrow().failed(t, dev));
                if let Some(image) = image {
                    img(image).size_full().object_fit(ObjectFit::ScaleDown).into_any_element()
                } else if failed || thumb.is_none() {
                    v_flex()
                        .gap_3()
                        .items_center()
                        .child(self.native(Some(icons::icon_source(entry)), 64., fs::icon_for(entry), muted))
                        .when(!playable, |d| d.child(div().text_sm().text_color(muted).whitespace_normal()
                            .child(format!("{} · {}", entry.kind, fs::format_size(entry.size))))
                            .child(div().text_sm().text_color(muted).child(entry.modified_text())))
                        .into_any_element()
                } else {
                    loading()
                }
            }
            PreviewContent::Folder { stats, measuring } => {
                let modified = entry.modified_text();
                let mut summary = match stats {
                    Some(stats) => format!("{} · {} files · {} folders", fs::format_size(stats.bytes), stats.files, stats.dirs),
                    None if *measuring => "Calculating folder size…".into(),
                    None => "Folder size unavailable".into(),
                };
                if *measuring && stats.is_some() {
                    summary.push_str(" so far…");
                }
                if stats.is_some_and(|stats| stats.skipped > 0) {
                    summary.push_str(if *measuring { " (some items skipped)" } else { " (partial, some items were skipped)" });
                }
                h_flex()
                    .items_center()
                    .gap_4()
                    // In Peek, centre it vertically in the window.
                    .when(peek, |d| d.size_full())
                    .child(self.native(Some(icons::icon_source(entry)), 64., fs::icon_for(entry), muted))
                    .child(v_flex().min_w_0().gap_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).truncate().child(entry.name.clone()))
                        .child(div().id("preview-folder-summary").role(Role::Label).aria_value(SharedString::from(summary.clone())).text_sm().child(summary))
                        .when(!modified.is_empty(), |d| d.child(div().text_sm().text_color(muted).child(format!("Modified {modified}")))))
                    .into_any_element()
            }
            PreviewContent::Text(doc) if doc.flavor == preview::TextFlavor::Markdown => v_flex()
                .id("preview-markdown")
                .size_full()
                .overflow_y_scroll()
                .when(peek, |d| d.track_scroll(&self.peek_scroll))
                .text_sm()
                .child(gpui_kit::component::text::TextView::markdown("preview-markdown-text", SharedString::from(doc.text.clone())).selectable(true))
                .into_any_element(),
            PreviewContent::Text(doc) => {
                let doc = doc.clone();
                let lines = doc.line_count();
                let note = text_note(&doc);
                let body = doc.clone();
                v_flex()
                    .id("preview-text")
                    .role(Role::Document)
                    .aria_label(SharedString::from(format!("Text, {lines} lines, {}", doc.encoding.label())))
                    .size_full()
                    .child(
                        uniform_list("preview-text-lines", lines, move |range, _, _| {
                            range.map(|i| div().h(px(18.)).whitespace_nowrap().overflow_hidden().child(body.line(i).to_string())).collect()
                        })
                        .flex_1()
                        .font_family("Consolas")
                        .text_sm()
                        .text_color(fg)
                        .track_scroll(list_scroll),
                    )
                    .child(div().pt_1().text_xs().text_color(muted).child(note))
                    .into_any_element()
            }
            PreviewContent::Table(table) => self.render_table(table.clone(), list_scroll, cx),
            PreviewContent::Hex { bytes, truncated } => {
                let bytes = bytes.clone();
                let lines = bytes.len().div_ceil(16);
                let note = if *truncated { format!("First {} shown (hex)", fs::format_size(bytes.len() as u64)) } else { format!("{} (hex)", fs::format_size(bytes.len() as u64)) };
                v_flex()
                    .id("preview-hex")
                    .role(Role::Document)
                    .aria_label("Hex view")
                    .size_full()
                    .child(
                        uniform_list("preview-hex-lines", lines, move |range, _, _| {
                            range.map(|i| div().h(px(18.)).whitespace_nowrap().child(preview::hex_line(&bytes, i))).collect()
                        })
                        .flex_1()
                        .font_family("Consolas")
                        .text_sm()
                        .text_color(fg)
                        .track_scroll(list_scroll),
                    )
                    .child(div().pt_1().text_xs().text_color(muted).child(note))
                    .into_any_element()
            }
            PreviewContent::Pdf(_) if !peek && self.peek_is_shown() => div().text_sm().text_color(muted).child("Shown in Peek.").into_any_element(),
            PreviewContent::Pdf(info) => self.render_pdf(info, peek, scale, cx),
        }
    }

    fn render_table(&self, table: std::sync::Arc<preview::Table>, scroll: &UniformListScrollHandle, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, fg) = (theme.muted_foreground, theme.border, theme.foreground);
        const CELL: f32 = 150.;
        let columns = table.columns;
        let rows = table.rows.len();
        let note = format!("{rows} rows · {columns} columns{}", if table.truncated { " (beginning of the file)" } else { "" });
        let row = move |cells: &[String], header: bool| {
            h_flex()
                .h(px(22.))
                .flex_shrink_0()
                .border_b_1()
                .border_color(border)
                .when(header, |d| d.font_weight(FontWeight::SEMIBOLD))
                .children((0..columns).map(|c| div().w(px(CELL)).flex_shrink_0().px_1p5().truncate().child(cells.get(c).cloned().unwrap_or_default())))
        };
        let body = table.clone();
        v_flex()
            .id("preview-table")
            .role(Role::Table)
            .aria_label(SharedString::from(note.clone()))
            .size_full()
            .text_sm()
            .text_color(fg)
            .child(
                uniform_list("preview-table-rows", rows, move |range, _, _| range.map(|i| row(&body.rows[i], i == 0)).collect())
                    .flex_1()
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .track_scroll(scroll),
            )
            .child(div().pt_1().text_xs().text_color(muted).child(note))
            .into_any_element()
    }

    /// Visible PDF pages (with neighbours) rendered at the current width; the rest are spacers.
    fn render_pdf(&self, info: &std::sync::Arc<crate::pdf::PdfInfo>, peek: bool, scale: f32, cx: &mut Context<Self>) -> AnyElement {
        const GAP: f32 = 12.;
        const PAD: f32 = 12.;
        let muted = cx.theme().muted_foreground;
        let key = self.preview.as_ref().map(|p| p.key);
        let Some(view) = self.pdf_view.as_ref().filter(|v| Some(v.key) == key) else {
            return div().text_sm().text_color(muted).child("Loading PDF…").into_any_element();
        };
        let scroll = if peek { &self.peek_scroll } else { &self.pane_pdf_scroll };
        let viewport = scroll.bounds().size;
        let width = (f32::from(viewport.width) - PAD * 2.).max(120.);
        let view_h = f32::from(viewport.height).max(1.);
        let top = -f32::from(scroll.offset().y);
        let heights: Vec<f32> = info.pages.iter().map(|(w, h)| (width * h / w).max(1.)).collect();
        let count = heights.len();
        let mut y = PAD;
        let (mut first, mut last) = (None, 0);
        for (i, h) in heights.iter().enumerate() {
            if y < top + view_h && y + h > top {
                first.get_or_insert(i);
                last = i;
            }
            y += h + GAP;
        }
        let first = first.unwrap_or(0);
        let last = last.max(first).min(count.saturating_sub(1));
        view.visible.set(Some((first, last)));
        // The visible pages first, then one neighbour each side.
        let want = (first..=last).chain([first.checked_sub(1), Some(last + 1).filter(|&n| n < count)].into_iter().flatten());
        view.want(want, crate::pdf::quantize(width * scale));
        let lo = first.saturating_sub(2);
        let hi = (last + 2).min(count.saturating_sub(1));
        let before: f32 = heights[..lo].iter().map(|h| h + GAP).sum();
        let after: f32 = heights.get(hi + 1..).map_or(0., |rest| rest.iter().map(|h| h + GAP).sum());
        let pages = (lo..=hi).filter(|&i| i < count).map(|i| {
            let page = div().id(("pdf-page", i)).role(Role::Image).aria_label(SharedString::from(format!("Page {} of {count}", i + 1)))
                .w(px(width)).h(px(heights[i])).flex_shrink_0().bg(rgb(0xffffff)).shadow_sm();
            match view.image(i) {
                Some(image) => page.child(img(image).size_full().object_fit(ObjectFit::Fill)),
                None => page,
            }
        });
        let label = if first == last { format!("Page {} of {count}", first + 1) } else { format!("Pages {}–{} of {count}", first + 1, last + 1) };
        div()
            .size_full()
            .relative()
            .child(
                v_flex()
                    .id(if peek { "peek-pdf" } else { "pane-pdf" })
                    .role(Role::Document)
                    .aria_label(SharedString::from(label.clone()))
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    .items_center()
                    .p(px(PAD))
                    .gap(px(GAP))
                    .child(div().h(px((before - GAP).max(0.))).flex_shrink_0())
                    .children(pages)
                    .child(div().h(px((after - GAP).max(0.))).flex_shrink_0()),
            )
            .child(div().absolute().bottom(px(8.)).right(px(14.)).px_2().py_0p5().rounded_md().bg(black().opacity(0.6)).text_xs().text_color(rgb(0xffffff)).child(label))
            .into_any_element()
    }

    /// Peek's image: fit by default; wheel zooms around the cursor, drag pans, double-click
    /// toggles fit / 100%. Zooming past the display-sized texture decodes full resolution.
    fn render_peek_image(&self, image: std::sync::Arc<RenderImage>, dimensions: (u32, u32), alpha: bool, full: bool, scale: f32, cx: &mut Context<Self>) -> AnyElement {
        let area_cell = self.peek_image_area.clone();
        let area = area_cell.get().map(|b| (f32::from(b.size.width), f32::from(b.size.height))).unwrap_or((800., 600.));
        // At 100% one image pixel is one device pixel.
        let natural = (dimensions.0 as f32 / scale, dimensions.1 as f32 / scale);
        let fit = preview::zoom::fit(natural, area);
        let state = self.peek_zoom.unwrap_or(ImageZoom { zoom: fit, offset: (0., 0.) });
        let shown = (natural.0 * state.zoom, natural.1 * state.zoom);
        let offset = preview::zoom::clamp(state.offset, shown, area);
        let _ = full;
        let percent = (state.zoom * 100.).round();
        let zoomed = self.peek_zoom.is_some();
        let pannable = shown.0 > area.0 + 0.5 || shown.1 > area.1 + 0.5;
        div()
            .id("peek-image")
            .role(Role::Image)
            .aria_label(SharedString::from(format!("Image, {} × {} pixels, {percent}%", dimensions.0, dimensions.1)))
            .size_full()
            .relative()
            .overflow_hidden()
            .when(pannable, |d| d.cursor(if self.peek_pan.is_some() { CursorStyle::ClosedHand } else { CursorStyle::OpenHand }))
            // The fit is computed from the area measured last frame, so when it changes (first
            // open, Peek resized to the image) render once more with the real size right away,
            // rather than waiting for some unrelated event like a mouse move.
            .child(canvas(move |bounds, window, _| {
                if area_cell.replace(Some(bounds)) != Some(bounds) {
                    window.on_next_frame(|window, _| window.refresh());
                }
            }, |_, _, _, _| {}).absolute().inset_0())
            // Inside Peek's border, so its width less than the outer radius.
            .child(peek_image_canvas(image, if zoomed { PeekPlacement::At { offset, shown } } else { PeekPlacement::Fit { natural } }, alpha, PEEK_CORNER_RADIUS - PEEK_BORDER, self.peek_image_epoch.clone()))
            .when(zoomed, |d| d.child(div().absolute().bottom(px(8.)).right(px(10.)).px_2().py_0p5().rounded_md()
                .bg(black().opacity(0.6)).text_xs().text_color(rgb(0xffffff)).child(format!("{percent}%"))))
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, window, cx| {
                let notches = match ev.delta {
                    ScrollDelta::Lines(lines) => lines.y,
                    ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / 50.,
                };
                if notches == 0. {
                    return;
                }
                let Some(bounds) = this.peek_image_area.get() else { return };
                let cursor = (f32::from(ev.position.x - bounds.left()), f32::from(ev.position.y - bounds.top()));
                this.zoom_peek_image(ZoomTarget::Step(notches), Some(cursor), window.scale_factor(), cx);
                cx.stop_propagation();
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                if ev.click_count == 2 {
                    // Double-click: 100% around the cursor, or back to fit.
                    let Some(bounds) = this.peek_image_area.get() else { return };
                    let cursor = (f32::from(ev.position.x - bounds.left()), f32::from(ev.position.y - bounds.top()));
                    let target = if this.peek_zoom.is_some() { ZoomTarget::Fit } else { ZoomTarget::Actual };
                    this.zoom_peek_image(target, Some(cursor), window.scale_factor(), cx);
                } else if pannable {
                    this.peek_pan = Some(ev.position);
                }
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                let Some(last) = this.peek_pan else { return };
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.peek_pan = None;
                    cx.notify();
                    return;
                }
                let delta = ev.position - last;
                this.peek_pan = Some(ev.position);
                let current = this.peek_zoom.unwrap_or(ImageZoom { zoom: fit, offset });
                let moved = (offset.0 + f32::from(delta.x), offset.1 + f32::from(delta.y));
                this.peek_zoom = Some(ImageZoom { zoom: current.zoom, offset: preview::zoom::clamp(moved, shown, area) });
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.peek_pan.take().is_some() {
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    fn render_peek_media(&self, index: usize, kind: media::Kind, show_controls: bool, scale: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (accent, muted, bg) = (theme.primary, theme.muted_foreground, theme.background);
        let [play, repeat, mute, volume] = &self.peek_controls[PEEK_HEADER_CONTROLS..] else { unreachable!() };
        let enabled = self.peek_controls_enabled(index);
        let (can_play, ready) = (enabled[PEEK_HEADER_CONTROLS], enabled[PEEK_HEADER_CONTROLS + 1]);
        let state = &self.peek_media_status;
        let play_label = if state.playing { "Pause" } else if !can_play { "Loading…" } else { "Play" };
        let play_icon = if state.playing { "icons/pause.svg" } else { "icons/play.svg" };
        let mute_label = if state.muted { "Unmute" } else { "Mute" };
        let mute_icon = if state.muted { "icons/volume-x.svg" } else { "icons/volume-2.svg" };
        let repeat_label = if state.repeating { "Turn repeat off" } else { "Turn repeat on" };
        let progress = if state.duration > 0.0 { (state.position / state.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
        // While dragging (and briefly after) show where the user put the thumb.
        let progress = self.peek_track_fraction(ScrubTrack::Position, progress);
        let position = if state.duration > 0.0 { f64::from(progress) * state.duration } else { state.position };
        let stamp = |seconds: f64| {
            let seconds = seconds.max(0.0) as u64;
            format!("{}:{:02}", seconds / 60, seconds % 60)
        };
        let time = format!("{} / {}", stamp(position), stamp(state.duration));
        let video = self.peek_playback.as_ref().filter(|_| self.peek_uses_video_surface(kind));
        let picture = if let Some(video) = video {
            let surface = video.surface.clone();
            let shown = self.peek_is_shown();
            // The video window sits behind Peek and shows through this transparent area. Until
            // it's placed, fill the area: otherwise switching videos showed the desktop through,
            // as if Peek had closed and reopened.
            let placed = state.video_shown;
            let placeable = self.peek_video_placeable;
            div().id("peek-video").role(Role::Image).aria_label("Video playback").size_full()
                .when(!placed, |d| d.bg(black()).rounded(px(PEEK_CORNER_RADIUS - PEEK_BORDER)))
                .when(shown && placeable, |d| d.child(canvas(move |bounds, window, _| surface.layout(bounds, window), |_, _, _, _| {}).size_full()))
                .into_any_element()
        } else if kind == media::Kind::Audio || state.has_video == Some(false) {
            div().size_full().bg(bg).rounded(px(PEEK_CORNER_RADIUS - PEEK_BORDER)).flex().items_center().justify_center().text_color(accent)
                .child(icon("icons/music.svg").large()).into_any_element()
        } else {
            div().size_full().bg(bg).p_3().child(self.render_preview_body(true, scale, cx)).into_any_element()
        };
        if !show_controls && state.error.is_none() {
            return picture;
        }
        let timeline = self.peek_media_track(ScrubTrack::Position, progress, ready && state.duration > 0., cx);
        let volume_fraction = self.peek_track_fraction(ScrubTrack::Volume, f32::from(state.volume) / 100.);
        let volume_label = format!("{}%", (volume_fraction * 100.).round());
        let volume_track = self.peek_media_track(ScrubTrack::Volume, volume_fraction, ready, cx);
        let rail = h_flex()
            .id("peek-transport")
            .role(Role::Group)
            .aria_label("Playback controls")
            .h(px(PEEK_TRANSPORT_HEIGHT))
            .px_2()
            .gap_2()
            .flex_shrink_0()
            .when(video.is_some(), |d| d.absolute().bottom_0().left_0().right_0())
            .bg(rgb(0x16191f).opacity(0.76))
            // GPUI clips children to a rectangle, not Peek's rounded corners, so round the bar itself.
            .rounded_b(px(PEEK_CORNER_RADIUS))
            .text_color(rgb(0xf1f3f5))
            .child(self.button("peek-media-play", Some(play_icon), None, play_label, can_play, cx,
                |this, _, w, cx| this.toggle_peek_playback(w, cx)).track_focus(play))
            .child(div().id("peek-media-time").role(Role::Label).aria_value(SharedString::from(time.clone()))
                .flex_shrink_0().text_xs().text_color(rgb(0xd2d7df)).child(time))
            .child(timeline)
            .child(self.button("peek-media-repeat", Some("icons/repeat.svg"), None, repeat_label, ready, cx, |this, _, _, _| {
                if let Some(playback) = &this.peek_playback {
                    playback.send(media::Command::Repeat);
                }
            }).track_focus(repeat).when(state.repeating, |d| d.text_color(accent)))
            .child(self.button("peek-media-mute", Some(mute_icon), None, mute_label, ready, cx, |this, _, _, _| {
                if let Some(playback) = &this.peek_playback {
                    playback.send(media::Command::Mute);
                }
            }).track_focus(mute))
            .child(v_flex()
                .id("peek-media-volume")
                .role(Role::Slider)
                .aria_label("Volume")
                .aria_value(SharedString::from(volume_label.clone()))
                .aria_numeric_value(f64::from(state.volume))
                .aria_numeric_value_step(5.)
                .track_focus(volume)
                .tab_stop(ready)
                .focus_visible(|d| d.border_color(rgb(0xe7eef7)))
                .border_1().border_color(transparent_black()).rounded_sm()
                .w(px(46.)).h(px(32.)).flex_shrink_0().px_1()
                .child(div().text_xs().text_center().child(volume_label))
                .child(volume_track));
        v_flex().size_full().relative()
            .child(div().flex_1().min_h_0().overflow_hidden().child(picture))
            .when_some(state.error.as_ref(), |d, error| d.child(div().id("peek-media-error").role(Role::Status)
                .aria_label(SharedString::from(error.clone())).bg(bg).text_sm().text_color(muted).p_2().child(error.clone())))
            .when(show_controls, |d| d.child(rail))
            .into_any_element()
    }

    /// A transport slider. Press to jump, drag to scrub (throttled seeks; see
    /// `Explorer::scrub_peek`); the drag keeps working outside the track until release.
    fn peek_media_track(&self, track: ScrubTrack, progress: f32, enabled: bool, cx: &mut Context<Self>) -> Div {
        fn fraction_at(rect: Bounds<Pixels>, x: Pixels) -> Option<f32> {
            let width = f32::from(rect.size.width);
            (width > 0.).then(|| (f32::from(x - rect.left()) / width).clamp(0., 1.))
        }
        let bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::default()));
        let track_bounds = bounds.clone();
        let drag_bounds = bounds.clone();
        let dragging = self.peek_scrub.as_ref().is_some_and(|scrub| scrub.track == track);
        let entity = cx.entity().downgrade();
        div().relative().flex_1().min_w_0().h(px(18.)).flex().items_center()
            .child(div().w_full().h(px(3.)).rounded_full().bg(rgb(0x59616b))
                .child(div().h_full().w(relative(progress)).rounded_full().bg(rgb(0xe7eef7))))
            .child(canvas(move |rect, _, _| track_bounds.set(rect), move |_, _, window, _| {
                if !dragging {
                    return;
                }
                let (moved_bounds, moved_entity) = (drag_bounds.clone(), entity.clone());
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble { return; }
                    if let Some(fraction) = fraction_at(moved_bounds.get(), event.position.x) {
                        let _ = moved_entity.update(cx, |this, cx| {
                            this.scrub_peek(track, fraction, false);
                            cx.notify();
                        });
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left { return; }
                    let fraction = fraction_at(drag_bounds.get(), event.position.x);
                    let _ = entity.update(cx, |this, cx| {
                        let Some(fraction) = fraction.or_else(|| this.peek_scrub.as_ref().map(|scrub| scrub.fraction)) else { return };
                        this.scrub_peek(track, fraction, true);
                        if track == ScrubTrack::Volume {
                            let volume = this.peek_volume;
                            this.set_peek_volume(volume, true, cx);
                        }
                        cx.notify();
                    });
                });
            }).absolute().inset_0())
            .when(enabled, |d| d.cursor_pointer().on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if let Some(fraction) = fraction_at(bounds.get(), event.position.x) {
                    this.start_peek_scrub(track, fraction, cx);
                    cx.notify();
                }
            })))
    }

    fn peek_uses_video_surface(&self, kind: media::Kind) -> bool {
        kind == media::Kind::Video && self.peek_playback.is_some()
            && self.peek_media_status.has_video != Some(false) && self.peek_media_status.error.is_none()
    }

    pub fn peek_size(&self, viewport: Size<Pixels>, dpi: f32) -> Size<Pixels> {
        if self.peek_fullscreen {
            return viewport;
        }
        if let Some(user) = self.peek_user_size {
            return user.min(&viewport);
        }
        let content = self.preview.as_ref().map(|preview| &preview.content);
        match content {
            Some(PreviewContent::Image { dimensions: (width, height), .. })
            | Some(PreviewContent::ImagePending { dimensions: Some((width, height)) }) => {
                with_peek_border(fit_peek_visual(viewport, *width as f32 / dpi, *height as f32 / dpi, false), viewport)
            }
            Some(PreviewContent::Media(media::Kind::Video)) if self.peek_media_status.has_video != Some(false) => {
                let (width, height) = self.peek_video_size().map_or((800., 450.), |(w, h)| (w as f32 / dpi, h as f32 / dpi));
                with_peek_border(fit_peek_visual(viewport, width, height, true), viewport)
            }
            Some(PreviewContent::Media(_)) => size(px(560.), px(290.)).min(&viewport),
            // Just the icon and three lines of facts: no more room than that.
            Some(PreviewContent::Folder { .. }) => size(px(460.), px(140.)).min(&viewport),
            _ => size(px(920.), px(680.)).min(&viewport),
        }
    }

    fn render_peek(&self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (popover, border, bg) = (theme.popover, theme.border, theme.background);
        let name = self.tab().entries[index].name.clone();
        let has_previous = self.peek_neighbor(index, false).is_some();
        let has_next = self.peek_neighbor(index, true).is_some();
        let [previous, next, reload, copy_path, copy_image, open_with, fullscreen, open, close, ..] = &self.peek_controls;
        let keyboard = window.last_input_was_keyboard();
        let show_header = self.peek_header_hovered || (keyboard
            && self.peek_controls[..PEEK_HEADER_CONTROLS].iter().any(|control| control.is_focused(window)));
        let show_transport = self.peek_transport_hovered || self.peek_transport_until.is_some() || self.peek_scrub.is_some()
            || (keyboard && self.peek_controls[PEEK_HEADER_CONTROLS..].iter().any(|control| control.is_focused(window)));
        // Format, size and camera details for images, under the name.
        let details = match self.preview.as_ref().map(|preview| &preview.content) {
            Some(PreviewContent::Image { info, .. }) if !info.is_empty() => {
                Some(info.iter().map(|(_, value)| value.as_str()).collect::<Vec<_>>().join(" · "))
            }
            _ => None,
        };
        let details_tip = match self.preview.as_ref().map(|preview| &preview.content) {
            Some(PreviewContent::Image { info, .. }) => info.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        };
        let fullscreen_on = self.peek_fullscreen;
        let bounds = self.peek_bounds.clone();
        let content = self.preview.as_ref().map(|preview| &preview.content);
        let body = match content {
            Some(PreviewContent::Media(kind)) => self.render_peek_media(index, *kind, show_transport, window.scale_factor(), cx),
            _ => self.render_preview_body(true, window.scale_factor(), cx),
        };
        // Each new item fades in. Not video: it plays in a native window GPUI can't fade.
        let fade = cx.global::<Prefs>().peek_fade && !matches!(content, Some(PreviewContent::Media(_)));
        let body = match self.preview.as_ref().filter(|_| fade) {
            Some(preview) => div().size_full().child(body)
                .with_animation(("peek-fade", preview.key as usize), Animation::new(std::time::Duration::from_millis(140)), |d, t| d.opacity(t))
                .into_any_element(),
            None => body,
        };
        let image = matches!(content, Some(PreviewContent::Image { .. }));
        // The thumbnail shown while an image decodes is laid out exactly like the image, so
        // the swap doesn't flash Peek's padding around it.
        let image_layout = image || matches!(content, Some(PreviewContent::ImagePending { .. }));
        let media = matches!(content, Some(PreviewContent::Media(_)));
        let video = matches!(content, Some(PreviewContent::Media(kind)) if self.peek_uses_video_surface(*kind));
        // GPUI clips to rectangles, so the body's own background takes Peek's rounded corners
        // (the bottom ones only while the header sits above it in the flow).
        let inner_radius = px(PEEK_CORNER_RADIUS - PEEK_BORDER);
        let mut body = Some(div().flex_1().min_h_0().overflow_hidden().when(!media, |d| d.bg(bg))
            .map(|d| if show_header && !image_layout && !video { d.rounded_b(inner_radius) } else { d.rounded(inner_radius) })
            .when(image_layout || video, |d| d.absolute().inset_0())
            .when(!image_layout && !media, |d| d.p_3())
            .child(body));
        let visual_body = if image_layout || video { body.take() } else { None };
        v_flex()
            .id("peek")
            .relative()
            .track_focus(&self.peek_focus)
            .on_action(cx.listener(Self::peek_next_control))
            .on_action(cx.listener(Self::peek_previous_control))
            .on_action(cx.listener(Self::forward_peek_action::<NewTab>))
            .on_action(cx.listener(Self::forward_peek_action::<CloseTab>))
            .on_action(cx.listener(Self::forward_peek_action::<NextTab>))
            .on_action(cx.listener(Self::forward_peek_action::<PrevTab>))
            .on_action(cx.listener(Self::forward_peek_action::<Back>))
            .on_action(cx.listener(Self::forward_peek_action::<Forward>))
            .on_action(cx.listener(Self::forward_peek_action::<Up>))
            .on_action(cx.listener(Self::forward_peek_action::<Refresh>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab1>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab2>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab3>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab4>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab5>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab6>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab7>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateTab8>))
            .on_action(cx.listener(Self::forward_peek_action::<ActivateLastTab>))
            .capture_key_down(cx.listener(Self::peek_key_down))
            .role(Role::Dialog)
            .aria_label(SharedString::from(format!("Peek: {name}")))
            .key_context(PEEK_CONTEXT)
            .size_full()
            .font_family(cx.theme().font_family.clone())
            .text_color(cx.theme().foreground)
            // Pre-blended over the background so it's solid: around video the window behind
            // it is transparent (the video plays in its own window, inset within this border).
            .border(px(PEEK_BORDER))
            .border_color(bg.blend(cx.theme().foreground.opacity(0.16)))
            // Opaque base (except over video, which shows through from its own window) so the
            // translucent header and transport bar never reveal what's behind Peek.
            .when(!video, |d| d.bg(bg))
            .rounded(px(PEEK_CORNER_RADIUS))
            .overflow_hidden()
            .child(canvas(move |rect, _, _| bounds.set(Some(rect)), |_, _, _, _| {}).absolute().inset_0())
            .children(visual_body)
            .when(show_header, |d| d.child(
                h_flex()
                    .h(px(PEEK_HEADER_HEIGHT))
                    .flex_shrink_0()
                    .gap_2()
                    .px_3()
                    .bg(popover.opacity(0.76))
                    .rounded_t(px(PEEK_CORNER_RADIUS))
                    .border_b_1()
                    .border_color(border.opacity(0.45))
                    .child(
                        // Dragging the title area moves Peek; double-click toggles full screen.
                        v_flex()
                            .id("peek-title-area")
                            .min_w_0()
                            .flex_1()
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                if event.click_count >= 2 {
                                    this.toggle_peek_fullscreen(cx);
                                } else if !this.peek_fullscreen {
                                    this.peek_user_moved = true;
                                    win::begin_peek_move(win::native_window_id(window));
                                }
                            }))
                            .child(div().id("peek-title").text_sm().font_weight(FontWeight::SEMIBOLD).role(Role::Heading).aria_label(SharedString::from(name.clone())).truncate().tooltip(tip(name.clone())).child(name))
                            .when_some(details, |d, details| d.child(div().id("peek-details").text_xs().text_color(cx.theme().muted_foreground)
                                .truncate().tooltip(tip(details_tip.clone())).child(details))),
                    )
                    .child(self.button("peek-previous", Some("icons/chevron-up.svg"), None, "Previous item (Up)", has_previous, cx, |this, _, w, cx| this.step_peek(false, w, cx)).track_focus(previous))
                    .child(self.button("peek-next", Some("icons/chevron-down.svg"), None, "Next item (Down)", has_next, cx, |this, _, w, cx| this.step_peek(true, w, cx)).track_focus(next))
                    .child(self.button("peek-reload", Some("icons/refresh-cw.svg"), None, "Reload (F5)", true, cx, |this, _, _, cx| this.reload_preview(cx)).track_focus(reload))
                    .child(self.button("peek-copy-path", Some("icons/clipboard-copy.svg"), None, "Copy path (Ctrl+Shift+C)", true, cx, |this, _, _, cx| this.copy_peek_path(cx)).track_focus(copy_path))
                    .when(image, |d| d.child(self.button("peek-copy-image", Some("icons/copy.svg"), None, "Copy image (Ctrl+C)", true, cx, |this, _, _, _| this.copy_peek_image()).track_focus(copy_image)))
                    .child(self.button("peek-open-with", Some("icons/app-window.svg"), None, "Open with…", true, cx, |this, _, _, _| this.open_peek_with()).track_focus(open_with))
                    .child(self.button("peek-fullscreen", Some(if fullscreen_on { "icons/minimize-2.svg" } else { "icons/maximize-2.svg" }), None,
                        if fullscreen_on { "Exit full screen (F11)" } else { "Full screen (F11)" }, true, cx, |this, _, _, cx| this.toggle_peek_fullscreen(cx)).track_focus(fullscreen))
                    .child(self.button("peek-open", None, Some("Open"), "Open item", true, cx, |this, _, w, cx| this.open_peek_item(w, cx)).track_focus(open))
                    .child(self.button("peek-close", Some("icons/x.svg"), None, "Close Peek (Esc)", true, cx, |this, _, w, cx| this.close_peek(w, cx)).track_focus(close)),
            ))
            .children(body)
            .when(!fullscreen_on, |d| d.children(self.peek_resize_handles(cx)))
            .into_any_element()
    }

    /// Thin edge and corner strips that start the system sizing loop; the size the user
    /// drags to is kept for later items (see `PeekWindow::render`).
    fn peek_resize_handles(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        const EDGE: f32 = 5.;
        const CORNER: f32 = 12.;
        // (WMSZ_* edge, cursor, left, top, right, bottom, width, height): None = stretch.
        type Spec = (u32, CursorStyle, Option<f32>, Option<f32>, Option<f32>, Option<f32>, Option<f32>, Option<f32>);
        let specs: [Spec; 8] = [
            (1, CursorStyle::ResizeLeftRight, Some(0.), Some(CORNER), None, Some(CORNER), Some(EDGE), None),
            (2, CursorStyle::ResizeLeftRight, None, Some(CORNER), Some(0.), Some(CORNER), Some(EDGE), None),
            (3, CursorStyle::ResizeUpDown, Some(CORNER), Some(0.), Some(CORNER), None, None, Some(EDGE)),
            (6, CursorStyle::ResizeUpDown, Some(CORNER), None, Some(CORNER), Some(0.), None, Some(EDGE)),
            (4, CursorStyle::ResizeUpLeftDownRight, Some(0.), Some(0.), None, None, Some(CORNER), Some(CORNER)),
            (5, CursorStyle::ResizeUpRightDownLeft, None, Some(0.), Some(0.), None, Some(CORNER), Some(CORNER)),
            (7, CursorStyle::ResizeUpRightDownLeft, Some(0.), None, None, Some(0.), Some(CORNER), Some(CORNER)),
            (8, CursorStyle::ResizeUpLeftDownRight, None, None, Some(0.), Some(0.), Some(CORNER), Some(CORNER)),
        ];
        specs.into_iter().map(|(edge, cursor, left, top, right, bottom, width, height)| {
            div().id(("peek-resize", edge as usize)).absolute().cursor(cursor)
                .when_some(left, |d, v| d.left(px(v))).when_some(top, |d, v| d.top(px(v)))
                .when_some(right, |d, v| d.right(px(v))).when_some(bottom, |d, v| d.bottom(px(v)))
                .when_some(width, |d, v| d.w(px(v))).when_some(height, |d, v| d.h(px(v)))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    this.peek_resizing = true;
                    this.peek_user_moved = true;
                    win::begin_peek_resize(win::native_window_id(window), edge);
                    cx.stop_propagation();
                }))
                .into_any_element()
        }).collect()
    }

    fn details_body(&self, sel: &[std::sync::Arc<Entry>], cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let mut rows: Vec<(String, String)> = Vec::new();
        let header: AnyElement;
        match sel {
            [e] => {
                header = v_flex()
                    .gap_2()
                    .items_center()
                    .child(self.entry_image(e, 64., cx.global::<Prefs>().show_thumbnails, muted))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(e.name.clone()))
                    .into_any_element();
                rows.push(("Type".into(), e.kind.clone()));
                if !e.is_dir {
                    rows.push(("Size".into(), format!("{} ({} bytes)", fs::format_size(e.size), e.size)));
                }
                if let Some(o) = &e.original {
                    rows.push(("Original location".into(), o.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                    rows.push(("Date deleted".into(), e.modified_text()));
                } else {
                    if let Some(d) = &e.drive {
                        rows.push(("Status".into(), d.status_text()));
                    } else {
                        rows.push(("Modified".into(), e.modified_text()));
                    }
                    rows.push(("Location".into(), e.path.parent().map(|p| p.display().to_string()).unwrap_or_else(|| e.path.display().to_string())));
                }
                let mut attrs = Vec::new();
                for (bit, name) in [(fs::ATTR_READONLY, "Read-only"), (fs::ATTR_HIDDEN, "Hidden"), (fs::ATTR_SYSTEM, "System"), (fs::ATTR_REPARSE, "Link")] {
                    if e.attrs & bit != 0 {
                        attrs.push(name);
                    }
                }
                if e.content_unavailable() {
                    attrs.push("Online-only / offline");
                }
                if !attrs.is_empty() {
                    rows.push(("Attributes".into(), attrs.join(", ")));
                }
                if e.original.is_none() {
                    rows.extend(quickdraw_row(&e.path, e.is_dir, &self.drives, cx));
                }
            }
            [] => {
                let t = self.tab();
                header = div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t.location.title()).into_any_element();
                rows.push(("Items".into(), t.entries.len().to_string()));
                if let Some(d) = t.location.dir() {
                    rows.push(("Path".into(), d.display().to_string()));
                    rows.extend(quickdraw_row(d, true, &self.drives, cx));
                }
            }
            _ => {
                header = div().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!("{} items selected", sel.len())).into_any_element();
                if let Some(s) = self.render_selection().summary.clone() {
                    rows.push(("Selection".into(), s));
                }
            }
        }
        v_flex()
            .gap_2()
            .text_sm()
            .child(header)
            .children(rows.into_iter().map(|(k, v)| {
                v_flex().child(div().text_xs().text_color(muted).child(k)).child(div().whitespace_normal().child(v))
            }))
            .into_any_element()
    }

    // ---- overlays ------------------------------------------------------------------------------------

    /// The rows of a menu or of its open submenu (`in_sub`). Consecutive cells share a wrapping grid.
    fn menu_rows(&self, items: &[MenuItem], highlighted: Option<usize>, open_sub: Option<usize>, in_sub: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (hover, muted, danger, fg) = (theme.list_active, theme.muted_foreground, theme.danger, theme.foreground);
        let accent = win_accent(cx).0;
        let theme = cx.theme();
        let outline = theme.foreground.opacity(0.14);
        let hover_cb = move |i: usize, enabled: bool, is_sub: bool| {
            move |this: &mut Explorer, _: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Explorer>| {
                if !enabled {
                    return;
                }
                if in_sub {
                    if let Some(sub) = this.menu.as_mut().and_then(|m| m.sub.as_mut()) {
                        if sub.highlighted != Some(i) {
                            sub.highlighted = Some(i);
                            cx.notify();
                        }
                    }
                    return;
                }
                if is_sub {
                    this.open_submenu(i, false, cx);
                } else if let Some(m) = &mut this.menu {
                    if m.highlighted != Some(i) || m.sub.is_some() {
                        m.highlighted = Some(i);
                        m.sub = None;
                        cx.notify();
                    }
                }
            }
        };
        let click_cb = move |i: usize| {
            move |this: &mut Explorer, _: &ClickEvent, window: &mut Window, cx: &mut Context<Explorer>| {
                cx.stop_propagation();
                if in_sub { this.submenu_activate(i, window, cx) } else { this.menu_activate(i, window, cx) }
            }
        };
        let id_base = if in_sub { 10_000 } else { 0 };
        let mut out: Vec<AnyElement> = Vec::new();
        let mut grid: Vec<AnyElement> = Vec::new();
        let mut grid_cols: u16 = 7;
        // Equal columns across the menu's width, each cell centred in its column.
        let flush = |grid: &mut Vec<AnyElement>, cols: u16, out: &mut Vec<AnyElement>| {
            if !grid.is_empty() {
                // A row of swatches is one line of as many columns as swatches.
                let cols = if cols == 0 { grid.len().max(1) as u16 } else { cols };
                // Whole-pixel columns within about 240 px, the block centred in the menu.
                let column = (240. / cols as f32).floor();
                out.push(
                    h_flex()
                        .flex_shrink_0()
                        .flex_wrap()
                        .w(px(column * cols as f32))
                        .mx_auto()
                        .py_1()
                        .gap_y(px(2.))
                        .children(grid.drain(..).map(|cell| h_flex().w(px(column)).flex_shrink_0().justify_center().child(cell)))
                        .into_any_element(),
                );
            }
        };
        for (i, it) in items.iter().enumerate() {
            if !matches!(it, MenuItem::Cell { .. }) {
                flush(&mut grid, grid_cols, &mut out);
            }
            let lit = highlighted == Some(i);
            match it {
                MenuItem::Separator => out.push(div().flex_shrink_0().h(px(1.)).my(px(4.)).bg(outline).into_any_element()),
                MenuItem::Heading(text) => out.push(
                    div().flex_shrink_0().px(px(12.)).pt(px(6.)).pb(px(2.)).text_xs().font_weight(FontWeight::SEMIBOLD).text_color(muted).child(*text).into_any_element(),
                ),
                MenuItem::Cell { label, swatch, icon: cell_icon, tint, selected, .. } => {
                    let content: AnyElement = match (swatch, cell_icon) {
                        (Some(c), _) => div().size(px(14.)).rounded_full().bg(*c).into_any_element(),
                        (None, Some(p)) => icon(*p).small().text_color(tint.unwrap_or(fg)).into_any_element(),
                        (None, None) => icon("icons/circle-slash-2.svg").small().text_color(muted).into_any_element(),
                    };
                    // Swatches are smaller so all ten fit on one row.
                    let small = swatch.is_some() || cell_icon.is_none();
                    grid_cols = if small { 0 } else { 7 };
                    grid.push(
                        h_flex()
                            .id(("menu-cell", id_base + i))
                            .role(Role::MenuItemRadio)
                            .aria_label(SharedString::from(label.clone()))
                            .aria_selected(*selected)
                            .size(px(if small { 24. } else { 32. }))
                            .flex_shrink_0()
                            .justify_center()
                            .rounded_md()
                            .border_2()
                            .border_color(if *selected { accent } else { transparent_black() })
                            .when(lit, |d| d.bg(hover))
                            .cursor_pointer()
                            .on_mouse_move(cx.listener(hover_cb(i, true, false)))
                            .on_click(cx.listener(click_cb(i)))
                            .tooltip(dialog_tip(label.clone()))
                            .child(content)
                            .into_any_element(),
                    );
                }
                MenuItem::Submenu { label, icon: sub_icon, .. } => {
                    let rows = self.submenu_rows.clone();
                    out.push(
                        h_flex()
                            .id(("menu-item", id_base + i))
                            .role(Role::MenuItem)
                            .aria_label(SharedString::from(label.clone()))
                            .aria_expanded(open_sub == Some(i))
                            .relative()
                            .h(px(28.))
                            .flex_shrink_0()
                            .mx_1()
                            .pl_2()
                            .pr_2()
                            .gap_3()
                            .rounded_sm()
                            .text_sm()
                            .when(lit || open_sub == Some(i), |d| d.bg(hover))
                            .on_mouse_move(cx.listener(hover_cb(i, true, true)))
                            .on_click(cx.listener(click_cb(i)))
                            .child(h_flex().w(px(16.)).flex_shrink_0().justify_center().when_some(*sub_icon, |d, p| d.child(icon(p).small().text_color(muted))))
                            .child(div().flex_1().whitespace_nowrap().child(label.clone()))
                            .child(icon("icons/chevron-right.svg").small().text_color(muted))
                            .child(canvas(move |b, _, _| { rows.borrow_mut().insert(i, b); }, |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                            .into_any_element(),
                    );
                }
                MenuItem::Action { label, shortcut, enabled, checked, danger: is_danger, icon: item_icon, bold, tint, .. } => {
                    let enabled = *enabled;
                    let icon_el = |path: &'static str| icon(path).small().text_color(if *is_danger { danger } else { tint.unwrap_or(muted) }).into_any_element();
                    let check = |on: bool| h_flex().w(px(16.)).flex_shrink_0().justify_center().when(on, |d| d.child(icon("icons/check.svg").small())).into_any_element();
                    // A toggle with its own icon (a collection) keeps both: check, then icon.
                    let lead: Vec<AnyElement> = match (checked, item_icon) {
                        (Some(on), Some(p)) => vec![check(*on), h_flex().w(px(16.)).flex_shrink_0().justify_center().child(icon_el(p)).into_any_element()],
                        (Some(on), None) => vec![check(*on)],
                        (None, Some(p)) => vec![h_flex().w(px(16.)).flex_shrink_0().justify_center().child(icon_el(p)).into_any_element()],
                        (None, None) => vec![div().w(px(16.)).flex_shrink_0().into_any_element()],
                    };
                    out.push(
                        h_flex()
                            .id(("menu-item", id_base + i))
                            .role(Role::MenuItem)
                            .aria_label(SharedString::from(label.clone()))
                            .when_some(*checked, |d, c| d.aria_selected(c))
                            .h(px(28.))
                            .flex_shrink_0()
                            .mx_1()
                            .pl_2()
                            .pr_3()
                            .gap_3()
                            .rounded_sm()
                            .text_sm()
                            .when(*bold, |d| d.font_weight(FontWeight::SEMIBOLD))
                            .when(lit, |d| d.bg(hover))
                            .when(!enabled, |d| d.opacity(0.4))
                            .when(*is_danger, |d| d.text_color(danger))
                            .on_mouse_move(cx.listener(hover_cb(i, enabled, false)))
                            .on_click(cx.listener(click_cb(i)))
                            .children(lead)
                            .child(div().flex_1().whitespace_nowrap().child(label.clone()))
                            .when_some(*shortcut, |d, k| d.child(div().pl_6().text_xs().text_color(muted).child(k)))
                            .into_any_element(),
                    );
                }
            }
        }
        flush(&mut grid, grid_cols, &mut out);
        out
    }

    /// A menu's panel: a bordered, shadowed surface that scrolls when it doesn't fit.
    fn menu_panel(&self, id: &'static str, max_h: Pixels, rows: Vec<AnyElement>, scroll: Option<&ScrollHandle>, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let outline = theme.foreground.opacity(0.14);
        let list = v_flex().id(SharedString::from(format!("{id}-items"))).flex_1().min_h_0().py_1().overflow_y_scroll().children(rows);
        let list = match scroll {
            Some(handle) => list.track_scroll(handle),
            None => list,
        };
        v_flex()
            .id(id)
            .relative()
            .min_w(px(260.))
            .max_h(max_h)
            .bg(theme.popover)
            .border_1()
            // A faint tint of the text colour: visible against the menu in both themes.
            .border_color(outline)
            .rounded_lg()
            .shadow_lg()
            .overflow_hidden()
            .occlude()
            .child(list)
    }

    fn render_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.menu.as_ref()?;
        // Long menus scroll instead of leaving the window.
        let viewport = window.viewport_size();
        let fit = (viewport.height - px(16.)).max(px(120.));
        let max_h = menu.max_height.map_or(fit, |h| h.min(fit));
        let open_sub = menu.sub.as_ref().map(|s| s.parent);
        let rows = self.menu_rows(&menu.items, menu.highlighted, open_sub, false, cx);
        let sub_bounds = self.submenu_bounds.clone();
        let main = self
            .menu_panel("menu", max_h, rows, Some(&self.menu_scroll), cx)
            .key_context("Menu")
            .track_focus(&self.menu_focus)
            .role(Role::Menu)
            .aria_label(SharedString::from(menu.label.clone()))
            .on_mouse_down_out(cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                if sub_bounds.get().is_some_and(|b| b.contains(&ev.position)) {
                    return;
                }
                this.close_menu(window, cx)
            }))
            // Only drawn when the items don't fit: a thin thumb, a little wider on hover.
            .child(Scrollbar::vertical(&self.menu_scroll).mode(ScrollbarMode::Always).styles(|s| {
                s.track(|t| t.width(px(8.)).bg(transparent_black()).border_color(transparent_black()))
                    .thumb(|t| t.width(px(3.)).inset(px(2.)).radius(px(2.)).min_length(px(24.)))
                    .thumb_hover(|t| t.width(px(5.)).inset(px(2.)).radius(px(3.)))
                    .thumb_active(|t| t.width(px(5.)).inset(px(2.)).radius(px(3.)))
            }));

        // The submenu opens beside its row: to the right, or to the left when there's no room.
        let sub = menu.sub.as_ref().and_then(|sub| {
            let row = self.submenu_rows.borrow().get(&sub.parent).copied()?;
            let room_right = row.right() + px(268.) < viewport.width;
            let (corner, at) = if room_right {
                (Anchor::TopLeft, point(row.right() + px(2.), row.top() - px(5.)))
            } else {
                (Anchor::TopRight, point(row.left() - px(2.), row.top() - px(5.)))
            };
            let rows = self.menu_rows(&sub.items, sub.highlighted, None, true, cx);
            let record = self.submenu_bounds.clone();
            Some(
                deferred(
                    anchored().anchor(corner).position(at).snap_to_window_with_margin(px(8.)).child(
                        self.menu_panel("submenu", fit, rows, None, cx)
                            .role(Role::Menu)
                            .child(canvas(move |b, _, _| record.set(Some(b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full()),
                    ),
                )
                .with_priority(6),
            )
        });
        if sub.is_none() {
            self.submenu_bounds.set(None);
        }
        Some(
            div()
                .child(deferred(anchored().position(menu.position).snap_to_window_with_margin(px(8.)).child(main)).with_priority(5))
                .children(sub),
        )
    }

    /// A dialog footer button: the accent one is the default action, the rest are standard.
    fn dialog_button(
        &self,
        id: &'static str,
        label: &str,
        accent: bool,
        focus: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let (accent_bg, on_accent) = win_accent(cx);
        let theme = cx.theme();
        let (bg, fg, edge) = if accent {
            (accent_bg, on_accent, accent_bg)
        } else {
            (theme.secondary, theme.foreground, theme.foreground.opacity(0.12))
        };
        let ring = theme.ring;
        let el = h_flex()
            .id(id)
            .role(Role::Button)
            .aria_label(SharedString::from(label.to_string()))
            .tab_stop(true)
            .min_w(px(96.))
            .px_3()
            .h(px(32.))
            .justify_center()
            .rounded_md()
            .text_sm()
            .whitespace_nowrap()
            .cursor_pointer()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(edge)
            .focus_visible(move |s| s.border_color(ring))
            .hover(|d| d.opacity(0.9))
            .on_click(cx.listener(on_click))
            .child(label.to_string());
        if focus { el.track_focus(&self.dialog_focus) } else { el.focusable() }
    }

    /// A small standard button inside a dialog's body (Details, Retry, Close an app).
    fn inline_button(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        tooltip: &str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (bg, edge, ring) = (theme.secondary, theme.foreground.opacity(0.12), theme.ring);
        h_flex()
            .id(id.into())
            .role(Role::Button)
            .aria_label(SharedString::from(tooltip.to_string()))
            .focusable()
            .tab_stop(true)
            .flex_shrink_0()
            .h(px(26.))
            .px_2p5()
            .rounded_md()
            .text_xs()
            .whitespace_nowrap()
            .cursor_pointer()
            .bg(bg)
            .border_1()
            .border_color(edge)
            .focus_visible(move |s| s.border_color(ring))
            .hover(|d| d.opacity(0.9))
            .on_click(cx.listener(on_click))
            .child(label.to_string())
            .tooltip(dialog_tip(tooltip.to_string()))
    }

    /// One row of the "What happened" dialog (built by its virtual list as it scrolls into view).
    fn result_row(&mut self, i: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(Modal::Results { results, .. }) = &self.modal else { return div().into_any_element() };
        let Some(r) = results.get(i) else { return div().into_any_element() };
        let n = results.len();
        let theme = cx.theme();
        let (muted, danger, success) = (theme.muted_foreground, theme.danger, theme.success);
        let hairline = theme.foreground.opacity(0.08);
        let (label, color, glyph, msg) = match &r.outcome {
            Outcome::Done => ("Done", success, Some("icons/circle-check.svg"), String::new()),
            Outcome::Partial(m) => ("Partly done", danger, Some("icons/triangle-alert.svg"), m.clone()),
            Outcome::Skipped(m) => ("Skipped", muted, None, m.clone()),
            Outcome::Failed(m) => ("Failed", danger, Some("icons/triangle-alert.svg"), m.clone()),
            Outcome::Cancelled => ("Cancelled", muted, None, String::new()),
        };
        let problem = r.outcome.is_problem();
        let full = r.source.display().to_string();
        let name = r.source.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| full.clone());
        let parent = r.source.parent().map(|p| middle_ellipsis(&p.display().to_string(), 56)).unwrap_or_default();
        // A skip's reason reads as part of the location line; a failure's is its own line.
        let caption = if !problem && !msg.is_empty() && !parent.is_empty() { format!("{parent} · {msg}") } else { parent };
        let is_dir = r.source_is_dir;
        v_flex()
            .id(("result", i))
            .role(Role::ListItem)
            .aria_label(SharedString::from(format!("{label}: {full}. {msg}")))
            .py_2()
            .gap_1()
            .when(i + 1 < n, |d| d.border_b_1().border_color(hairline))
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(div().pt(px(1.)).child(self.type_icon(&r.source, is_dir, 16., muted)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(name))
                            .when(!caption.is_empty(), |d| d.child(div().text_xs().text_color(muted).truncate().child(caption))),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .text_xs()
                            .text_color(color)
                            .when_some(glyph, |d, g| d.child(icon(g).xsmall()))
                            .child(label),
                    ),
            )
            .when(problem && (!msg.is_empty() || r.holders.iter().any(|h| h.closable)), |d| {
                d.child(
                    h_flex()
                        .pl(px(24.))
                        .gap_2()
                        .child(div().flex_1().min_w_0().text_xs().text_color(danger).whitespace_normal().child(msg.clone()))
                        .children(r.holders.iter().enumerate().filter(|(_, h)| h.closable).map(|(j, h)| {
                            let holder = h.clone();
                            self.inline_button(
                                ("close-app", i * 64 + j),
                                &format!("Close {}", h.name),
                                &format!("Ask {} to close, as if you clicked its close button (it can ask to save first)", h.name),
                                cx,
                                move |this, _, _, cx| this.close_lock_holder(holder.clone(), cx),
                            )
                        })),
                )
            })
            .into_any_element()
    }

    /// The registered icon for a file or folder by its name (no disk access).
    fn type_icon(&self, path: &Path, is_dir: bool, size: f32, muted: Hsla) -> AnyElement {
        let ext = if is_dir { String::new() } else { path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default() };
        self.native(Some(Source::Type { ext, is_dir }), size, if is_dir { "icons/folder.svg" } else { "icons/file.svg" }, muted)
    }

    fn render_modal(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let modal = self.modal.as_ref()?;
        let theme = cx.theme();
        let (popover, border, muted, danger, success) = (theme.popover, theme.border, theme.muted_foreground, theme.danger, theme.success);
        let hairline = theme.foreground.opacity(0.08);
        let footer_bg = if theme.mode.is_dark() { black().opacity(0.18) } else { black().opacity(0.035) };
        let _ = window;

        let (title, detail, width, body, buttons): (String, Option<String>, f32, AnyElement, AnyElement) = match modal {
            Modal::Confirm { title, message, confirm, cancel, detail, danger: is_danger, .. } => {
                // A destructive confirm makes the safe choice the default; otherwise the action is.
                let safe = *is_danger;
                (
                    title.clone(),
                    detail.as_ref().map(|d| middle_ellipsis(d, 60)),
                    420.,
                    div().text_sm().whitespace_normal().child(message.clone()).into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(self.dialog_button("dlg-confirm", confirm, !safe, !safe, cx, |this, _, w, cx| this.confirm_modal(w, cx)))
                        .child(self.dialog_button("dlg-cancel", cancel, safe, safe, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::Properties(info) => {
                let mut rows = info.rows.clone();
                if info.needs_stats {
                    let size = match info.stats {
                        Some(s) => {
                            let qualifier = if s.skipped > 0 { " (partial, some items were skipped)" } else { "" };
                            format!("{} · {} files, {} folders{qualifier}", size_with_bytes(s.bytes), s.files, s.dirs)
                        }
                        None => "Calculating…".into(),
                    };
                    // Next to the location, where a file's size is.
                    let at = rows.iter().position(|(k, _)| k == "Location").map_or(rows.len(), |i| i + 1);
                    rows.insert(at, ("Size".into(), size));
                }
                let single = (info.paths.len() == 1).then(|| info.paths[0].clone());
                let paths = info.paths.clone();
                (
                    info.title.clone(),
                    None,
                    460.,
                    v_flex()
                        .text_sm()
                        .children(rows.into_iter().enumerate().map(|(i, (k, v))| {
                            // Groups as in Windows' own dialog: what and where · when · attributes.
                            let group_start = i > 0 && matches!(k.as_str(), "Created" | "Attributes" | "Capacity" | "Status");
                            let is_path = matches!(k.as_str(), "Location" | "Path" | "Network path");
                            let shown = if is_path { middle_ellipsis(&v, 44) } else { v.clone() };
                            h_flex()
                                .id(("prop", i))
                                .role(Role::Row)
                                .aria_label(SharedString::from(format!("{k}: {v}")))
                                .items_start()
                                .gap_3()
                                .py_1()
                                .when(group_start, |d| d.mt_2().pt_3().border_t_1().border_color(hairline))
                                .child(div().w(px(100.)).flex_shrink_0().text_xs().pt(px(2.)).text_color(muted).child(k))
                                .child(div().flex_1().min_w_0().whitespace_normal().child(shown))
                                .when(is_path, |d| d.tooltip(dialog_tip(v)))
                        }))
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .when_some(single, |d, p| {
                            d.child(self.dialog_button("dlg-winprops", "Windows Properties…", false, false, cx, move |this, _, _, _| this.windows_properties(p.clone())))
                        })
                        .child(self.dialog_button("dlg-copypath", "Copy path", false, false, cx, move |this, _, _, cx| {
                            let text = paths.iter().map(|p| format!("\"{}\"", p.display())).collect::<Vec<_>>().join("\r\n");
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            this.announce("Copied path");
                            cx.notify();
                        }))
                        .child(self.dialog_button("dlg-close", "Close", true, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::History => {
                let n = self.history.len();
                (
                    "Operation history".into(),
                    None,
                    500.,
                    if self.history.is_empty() {
                        div().text_sm().text_color(muted).child("No operations yet in this window.").into_any_element()
                    } else {
                        v_flex()
                            .id("history")
                            .role(Role::List)
                            .max_h(px(360.))
                            .overflow_y_scroll()
                            .children(self.history.iter().enumerate().map(|(i, rec)| {
                                let problems = rec.results.iter().any(|r| r.outcome.is_problem()) || !rec.details.is_empty();
                                let retry = rec.retryable().next().is_some();
                                let summary = outcome_summary(&rec.results);
                                let when = if summary.is_empty() { rec.when.clone() } else { format!("{} · {summary}", rec.when) };
                                h_flex()
                                    .id(("hist", i))
                                    .role(Role::ListItem)
                                    .aria_label(SharedString::from(format!("{}, {when}", rec.title)))
                                    .py_2()
                                    .gap_3()
                                    .text_sm()
                                    .when(i + 1 < n, |d| d.border_b_1().border_color(hairline))
                                    .child(icon(if problems { "icons/triangle-alert.svg" } else { "icons/circle-check.svg" }).small().text_color(if problems { danger } else { success }))
                                    .child(v_flex().flex_1().min_w_0().child(div().whitespace_normal().child(rec.title.clone())).child(div().text_xs().text_color(muted).child(when)))
                                    .child(self.inline_button(("hist-details", i), "Details", "Show what happened to each item", cx, move |this, _, w, cx| this.show_history_details(i, w, cx)))
                                    .when(retry, |d| {
                                        d.child(self.inline_button(("hist-retry", i), "Retry", "Retry the items that didn't finish", cx, move |this, _, w, cx| this.retry(i, w, cx)))
                                    })
                            }))
                            .into_any_element()
                    },
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(self.dialog_button("dlg-close", "Close", true, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::Results { title, results, record, list: results_list } => {
                let summary = outcome_summary(results);
                let headline = if summary.is_empty() { title.clone() } else { format!("{} — {summary}.", title.trim_end_matches('.')) };
                (
                    "What happened".into(),
                    None,
                    520.,
                    v_flex()
                        .gap_3()
                        .text_sm()
                        .child(div().whitespace_normal().child(headline))
                        .child(
                            // Virtual: a large operation's results build only the rows in view.
                            div().id("results").role(Role::List).child(
                                list(results_list.clone(), cx.processor(|this, i: usize, window, cx| this.result_row(i, window, cx)))
                                    .with_sizing_behavior(ListSizingBehavior::Infer)
                                    .max_h(px(320.)),
                            ),
                        )
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .when_some(record.clone().filter(|rec| self.history.iter().any(|h| h.title == rec.0 && h.when == rec.1 && h.retryable().next().is_some())), |d, rec| {
                            d.child(self.dialog_button("dlg-retry", "Retry failed", false, false, cx, move |this, _, w, cx| this.retry_record(&rec, w, cx)))
                        })
                        .child(self.dialog_button("dlg-close", "Close", true, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::CollectionName { target, error, .. } => {
                let creating = target.is_none();
                let empty = self.collection_input.read(cx).value().trim().is_empty();
                let ok = error.is_none() && !empty;
                (
                    if creating { "New collection".into() } else { "Rename collection".into() },
                    None,
                    420.,
                    v_flex()
                        .gap_1p5()
                        .text_sm()
                        .child(div().text_xs().text_color(muted).child("Name"))
                        .child(div().key_context("CollectionName").child(self.fluent_input(Input::new(&self.collection_input), &self.collection_input, window, cx)))
                        .child(
                            div()
                                .id("collection-name-error")
                                .role(Role::Alert)
                                .min_h(px(16.))
                                .text_xs()
                                .text_color(danger)
                                .children(error.clone()),
                        )
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            self.dialog_button("dlg-ws-ok", if creating { "Create" } else { "Rename" }, true, false, cx, |this, _, w, cx| this.submit_collection_name(w, cx))
                                .when(!ok, |d| d.opacity(0.45).cursor_default()),
                        )
                        .child(self.dialog_button("dlg-cancel", "Cancel", false, false, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::WebProvider { target, icon, enabled, error } => {
                let adding = target.is_none();
                let ok = error.is_none() && self.web_fields_filled(cx);
                let accent = accent_color(cx);
                let hover = cx.theme().list_hover;
                let scale = window.scale_factor();
                let field = |label: &'static str, state: &Entity<InputState>, hint: Option<&'static str>| {
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(muted).child(label))
                        .child(div().key_context("WebProvider").child(self.fluent_input(Input::new(state), state, window, cx)))
                        .when_some(hint, |d, h| d.child(div().text_xs().text_color(muted).whitespace_normal().child(h)))
                };
                let mut icons = h_flex().flex_wrap().gap_1();
                for (i, (name, path, label)) in crate::web::icon_choices().enumerate() {
                    // Unknown names show (and so select) the globe.
                    let chosen = icon.file().is_none() && icon.asset() == path;
                    icons = icons.child(
                        div()
                            .id(("web-icon", i))
                            .focusable()
                            .tab_stop(true)
                            .role(Role::RadioButton)
                            .aria_label(SharedString::from(format!("{label} icon")))
                            .aria_toggled(if chosen { Toggled::True } else { Toggled::False })
                            .size(px(30.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if chosen { accent } else { transparent_black() })
                            .focus_visible(move |s| s.border_color(accent))
                            .cursor_pointer()
                            .hover(move |d| d.bg(hover))
                            .tooltip(dialog_tip(label))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_web_dialog(Some(crate::web::ProviderIcon::Builtin(name.to_string())), None, cx)
                            }))
                            .child(crate::launcher::builtin_web_icon(path, 16., if chosen { accent } else { muted }, scale, cx)),
                    );
                }
                let file = icon.file().map(Path::to_path_buf);
                let image_row = h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("web-icon-file")
                            .focusable()
                            .tab_stop(true)
                            .role(Role::Button)
                            .aria_label("Use an image file as the icon")
                            .h(px(30.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if file.is_some() { accent } else { border })
                            .focus_visible(move |s| s.border_color(accent))
                            .cursor_pointer()
                            .hover(move |d| d.bg(hover))
                            .text_sm()
                            .on_click(cx.listener(|this, _, w, cx| this.pick_web_icon_file(w, cx)))
                            .child("Image file…"),
                    )
                    .when_some(file, |d, f| {
                        d.child(crate::launcher::web_icon(icon, 20., muted, scale, cx)).child(
                            div().flex_1().min_w_0().text_xs().text_color(muted).truncate().child(f.display().to_string()),
                        )
                    });
                let on = *enabled;
                let enabled_box = h_flex()
                    .id("web-enabled")
                    .focusable()
                    .tab_stop(true)
                    .role(Role::CheckBox)
                    .aria_label("Enabled")
                    .aria_toggled(if on { Toggled::True } else { Toggled::False })
                    .gap_2()
                    .cursor_pointer()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(move |s| s.border_color(accent))
                    .text_sm()
                    .on_click(cx.listener(move |this, _, _, cx| this.set_web_dialog(None, Some(!on), cx)))
                    .child(
                        div()
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .border_1()
                            .when(on, |d| d.bg(accent).border_color(accent).child(Icon::new(IconName::Check).xsmall().text_color(white())))
                            .when(!on, |d| d.border_color(muted)),
                    )
                    .child("Enabled");
                (
                    if adding { "Add web search".into() } else { "Edit web search".into() },
                    None,
                    520.,
                    v_flex()
                        .gap_3()
                        .text_sm()
                        .child(div().text_xs().text_color(muted).whitespace_normal().child(
                            "Search the site for a test word, copy the address from the browser and replace the word with {q}. \
                             In Quickdraw, type the keyword, a space and what to search for.",
                        ))
                        .child(field("Title", &self.web_title_input, None))
                        .child(field("Keyword", &self.web_keyword_input, None))
                        .child(field("Search address", &self.web_url_input, Some("For example https://www.youtube.com/results?search_query={q}")))
                        .child(v_flex().gap_1().child(div().text_xs().text_color(muted).child("Icon")).child(icons).child(image_row))
                        .child(enabled_box)
                        .child(
                            div()
                                .id("web-provider-error")
                                .role(Role::Alert)
                                .min_h(px(16.))
                                .text_xs()
                                .text_color(danger)
                                .whitespace_normal()
                                .children(error.clone()),
                        )
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            self.dialog_button("dlg-web-ok", if adding { "Add" } else { "Save" }, true, false, cx, |this, _, w, cx| this.submit_web_provider(w, cx))
                                .when(!ok, |d| d.opacity(0.45).cursor_default()),
                        )
                        .child(self.dialog_button("dlg-cancel", "Cancel", false, false, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
        };

        let alert = matches!(modal, Modal::Confirm { .. });
        Some(
            deferred(
                div()
                    .id("modal-overlay")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(black().opacity(0.3))
                    .occlude()
                    .child(
                        v_flex()
                            .id("dialog")
                            .key_context("Dialog")
                            .role(if alert { Role::AlertDialog } else { Role::Dialog })
                            .aria_label(SharedString::from(title.clone()))
                            .w(px(width))
                            .max_w(relative(0.92))
                            .bg(popover)
                            .border_1()
                            .border_color(border)
                            .rounded_lg()
                            .shadow_lg()
                            .overflow_hidden()
                            .child(
                                v_flex()
                                    .p_6()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(div().id("dialog-title").text_size(px(20.)).line_height(px(28.)).font_weight(FontWeight::SEMIBOLD).role(Role::Heading).child(title))
                                            .when_some(detail, |d, text| d.child(div().text_xs().text_color(muted).truncate().child(text))),
                                    )
                                    .child(body),
                            )
                            .child(div().px_6().py_4().bg(footer_bg).border_t_1().border_color(hairline).child(buttons)),
                    ),
            )
            .with_priority(10),
        )
    }
}

pub struct PeekWindow {
    explorer: WeakEntity<Explorer>,
    owner: isize,
    device_size: Option<(i32, i32)>,
    /// The size last actually applied to the window (`device_size` is the one requested).
    applied_size: Option<(i32, i32)>,
    fullscreen: bool,
    _observer: Subscription,
    _release: Subscription,
}

impl PeekWindow {
    pub fn new(explorer: &Entity<Explorer>, owner: isize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observer = cx.observe_in(explorer, window, |_, _, window, cx| {
            cx.notify();
            window.refresh();
        });
        // The window is reused while its Explorer lives and goes with it.
        let release = cx.observe_release_in(explorer, window, |_, _, window, _| window.remove_window());
        Self { explorer: explorer.downgrade(), owner, device_size: None, applied_size: None, fullscreen: false, _observer: observer, _release: release }
    }

    fn geometry(&self, window: &Window, cx: &App) -> (Size<Pixels>, f32) {
        let fullscreen = self.explorer.upgrade().is_some_and(|explorer| explorer.read(cx).peek_fullscreen);
        let geometry = if fullscreen { win::peek_monitor_geometry(self.owner) } else { win::peek_display_geometry(self.owner) };
        geometry.unwrap_or_else(|| {
            let viewport = window.display(cx).or_else(|| cx.primary_display())
                .map(|display| display.visible_bounds().size).unwrap_or_else(|| window.viewport_size());
            (viewport, window.scale_factor())
        })
    }

    fn device_size(size: Size<Pixels>, scale: f32) -> (i32, i32) {
        ((f32::from(size.width) * scale).round() as i32,
         (f32::from(size.height) * scale).round() as i32)
    }

    /// Loads the item and starts its media while still hidden; returns the window size in
    /// device pixels so it can be placed before the first visible frame.
    pub fn prepare(&mut self, session: u64, window: &mut Window, cx: &mut Context<Self>) -> Option<(i32, i32)> {
        let explorer = self.explorer.upgrade()?;
        let (viewport, scale) = self.geometry(window, cx);
        let size = explorer.update(cx, |this, cx| {
            if this.peek_session() != Some(session) { return None; }
            this.sync_preview(window, cx);
            this.peek_index()?;
            this.start_peek_media(window, cx);
            this.sync_peek_media_status(true);
            Some(this.peek_size(viewport, scale))
        })?;
        let device_size = Self::device_size(size, scale);
        self.device_size = Some(device_size);
        // Applied before the window is shown.
        self.applied_size = Some(device_size);
        cx.notify();
        window.refresh();
        Some(device_size)
    }
}

impl Render for PeekWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(explorer) = self.explorer.upgrade() else {
            window.defer(cx, |window, _| window.remove_window());
            return div().into_any_element();
        };
        let (viewport, scale) = self.geometry(window, cx);
        let applied = self.applied_size;
        let preview = explorer.update(cx, |this, cx| {
            // Sync first: a new selection in the main window retargets Peek here, whichever
            // window renders first; checking before it would blank Peek for a frame.
            this.sync_preview(window, cx);
            let Some(index) = this.peek_index() else {
                crate::explorer::peek_debug_state(|| format!("nothing (peek open {})", this.peek_session().is_some()));
                return None;
            };
            this.start_peek_media(window, cx);
            crate::explorer::peek_debug_state(|| {
                let content = match this.preview.as_ref().map(|p| &p.content) {
                    Some(PreviewContent::Media(kind)) => format!("{kind:?}"),
                    Some(PreviewContent::Loading) => "loading".into(),
                    Some(PreviewContent::ImagePending { .. }) => "image pending".into(),
                    Some(PreviewContent::Image { .. }) => "image".into(),
                    Some(_) => "other".into(),
                    None => "no preview".into(),
                };
                format!("{content}: playback {}, video window shown {}, shown {}",
                    this.peek_playback.is_some(), this.peek_media_status.video_shown, this.peek_is_shown())
            });
            if this.peek_resizing && !this.peek_fullscreen {
                // The system sizing loop is running: what the user drags to is the new size.
                this.peek_user_size = Some(window.viewport_size());
            }
            let size = Self::device_size(this.peek_size(viewport, scale), scale);
            let name = this.tab().entries[index].name.clone();
            let shown_session = this.shown_peek_session();
            let placement = (this.peek_fullscreen, this.peek_user_moved, this.peek_resizing);
            let size_pending = this.peek_size_pending();
            this.peek_video_placeable = this.peek_resizing || (!size_pending && applied == Some(size));
            Some((size, name, shown_session, placement, size_pending, this.render_peek(index, window, cx)))
        });
        let Some((size, name, shown_session, (fullscreen, moved, resizing), size_pending, contents)) = preview else {
            // Hidden between uses; kept for the next Peek.
            return div().into_any_element();
        };
        window.set_rem_size(cx.theme().font_size);
        window.set_window_title(&format!("{name} — Peek"));
        if resizing {
            // Already this size; placing it again would fight the sizing loop.
            self.device_size = Some(size);
            self.applied_size = Some(size);
            self.fullscreen = fullscreen;
        }
        // While the next item's size is still unknown, keep the current size rather than
        // jumping to a default and then again to the real size.
        if let Some(session) = shown_session.filter(|_| (self.device_size != Some(size) && !size_pending) || self.fullscreen != fullscreen) {
            self.device_size = Some(size);
            self.fullscreen = fullscreen;
            let hwnd = win::native_window_id(window);
            let owner = self.owner;
            let (width, height) = size;
            let explorer = self.explorer.clone();
            cx.spawn(async move |view, cx| {
                if !explorer.read_with(cx, |this, _| this.peek_session() == Some(session)).unwrap_or(false)
                    || !view.read_with(cx, |view, _| view.device_size == Some(size)).unwrap_or(false)
                {
                    return;
                }
                crate::explorer::peek_debug(|| format!("resize {width}x{height}"));
                if fullscreen {
                    win::fullscreen_peek_hwnd(hwnd, owner);
                } else if moved {
                    win::resize_peek_in_place(hwnd, width, height);
                } else {
                    win::center_peek_hwnd(hwnd, owner, width, height);
                }
                // Now the video can go in, at the new size.
                let _ = view.update(cx, |view, cx| {
                    view.applied_size = Some(size);
                    cx.notify();
                });
            }).detach();
        }
        contents
    }
}

// ---- pane workspace ------------------------------------------------------------------------

impl Explorer {
    /// One pane: the window as it always was (tabs in the title bar, one toolbar).
    fn render_single(&mut self, root: Stateful<Div>, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let pane = self.layout.focused;
        let is_settings = self.tab().location == Location::Settings;
        let header = (!is_settings && !self.grid().tiles && self.tab().mode == ViewMode::Details).then(|| self.render_header(cx).into_any_element());
        let side = if is_settings { None } else { self.render_side_pane(cx) };
        let main = if is_settings {
            self.render_settings(window, cx).into_any_element()
        } else {
            self.render_list(window, cx).into_any_element()
        };
        let geom = self.pane_geom.clone();
        self.ops_overlay.set(None);
        let ops_overlay = self.render_ops_overlay(cx);
        // No title bar bottom border: it would draw a line between the active tab and the toolbar.
        root.child(TitleBar::new().pl(px(8.)).border_b_0().child(self.render_tab_strip(pane, true, window, cx)))
            .child(self.render_toolbar(cx))
            .when(!is_settings && cx.global::<Prefs>().show_command_bar, |d| d.child(self.render_command_bar(false, cx)))
            .when(!is_settings, |d| d.child(self.render_banners(cx)))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(window, cx))
                    .child(
                        v_flex()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(canvas(move |b, _, _| geom.borrow_mut().entry(pane).or_default().body = b, |_, _, _, _| {}).absolute().size_full())
                            .children(header)
                            .child(main)
                            .child(self.render_status(true, cx))
                            .children(self.dock_overlay(pane, cx))
                            .children(ops_overlay),
                    )
                    .children(side),
            )
    }

    /// Two or more panes: each with its own tabs, address row, files and status, side by side
    /// or stacked, sharing the title bar, command bar, sidebar and preview / details pane.
    fn render_workspace(&mut self, root: Stateful<Div>, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let is_settings = self.tab().location == Location::Settings;
        let side = if is_settings { None } else { self.render_side_pane(cx) };
        let tree = self.layout.visible_root();
        // Track the width of the top-right pane when it has to share its strip with the
        // window controls. An open Preview or Details pane already leaves room for them.
        let caption_width = side.is_none().then(|| window.viewport_size().width - px(cx.global::<Prefs>().sidebar_width + 5.));
        let body = self.render_node(&tree, true, caption_width, window, cx);
        self.ops_overlay.set(None);
        let ops_overlay = self.render_ops_overlay(cx);
        let (sidebar_bg, sidebar_border) = (cx.theme().sidebar, cx.theme().sidebar_border);
        root.child(div().absolute().top_0().left_0().right_0().child(TitleBar::new().h(PANE_TAB_HEIGHT).border_b_0()))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div().relative().h_full().flex_shrink_0().pt(PANE_TAB_HEIGHT).bg(sidebar_bg)
                            .child(div().absolute().top_0().right_0().h(PANE_TAB_HEIGHT).w(px(1.)).bg(sidebar_border))
                            .child(self.render_sidebar(window, cx)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(div().relative().flex().flex_1().min_h_0().min_w_0().child(body).children(ops_overlay))
                            .when(!is_settings && cx.global::<Prefs>().show_command_bar, |d| d.child(self.render_command_bar(true, cx)))
                            // Keep one screen-reader announcer without reserving a second status row.
                            .child(
                                LiveRegion::new("announcer", self.announcement.clone())
                                    .absolute()
                                    .size_0()
                                    .overflow_hidden(),
                            ),
                    )
                    .children(side.map(|side| div().h_full().flex_shrink_0().pt(PANE_TAB_HEIGHT).child(side))),
            )
    }

    fn render_node(&mut self, node: &crate::panes::Node, top: bool, caption_width: Option<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use crate::panes::{Axis, Node};
        match node {
            Node::Leaf(p) => self.render_pane(*p, top, caption_width, window, cx),
            Node::Split { id, axis, ratio, a, b } => {
                let (sid, row, ratio) = (*id, *axis == Axis::Row, *ratio);
                let first = self.render_node(a, top, caption_width.filter(|_| !row), window, cx);
                let second = self.render_node(b, top && row, caption_width.filter(|_| row).map(|width| width * (1. - ratio) - px(5.)), window, cx);
                let theme = cx.theme();
                let (border, accent) = (theme.border, accent_color(cx));
                let geom = self.split_geom.clone();
                let splitter = div()
                    .id(("splitter", sid as usize))
                    .role(Role::Splitter)
                    .aria_label(if row { "Resize panes left and right. Left / Right arrow keys move it." } else { "Resize panes up and down. Up / Down arrow keys move it." })
                    .aria_numeric_value((ratio * 100.).round() as f64)
                    .focusable()
                    .tab_stop(true)
                    .occlude()
                    .flex_shrink_0()
                    .when(row, |d| d.w(px(5.)).h_full().cursor(CursorStyle::ResizeLeftRight))
                    .when(!row, |d| d.h(px(5.)).w_full().cursor(CursorStyle::ResizeUpDown))
                    .bg(border.opacity(0.5))
                    .focus_visible(move |d| d.bg(accent))
                    .when(self.split_drag == Some(sid), |d| d.bg(accent.opacity(0.6)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.split_drag = Some(sid);
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        let delta = match (ev.keystroke.key.as_str(), row) {
                            ("left", true) | ("up", false) => -0.05,
                            ("right", true) | ("down", false) => 0.05,
                            _ => return,
                        };
                        cx.stop_propagation();
                        this.nudge_split(sid, delta, cx);
                    }));
                let side = |d: Div| d.flex().min_w_0().min_h_0().overflow_hidden();
                let first = side(div())
                    .flex_shrink_0()
                    .when(row, |d| d.h_full().w(relative(ratio)))
                    .when(!row, |d| d.w_full().h(relative(ratio)))
                    .child(first);
                let second = side(div()).flex_1().when(row, |d| d.h_full()).when(!row, |d| d.w_full()).child(second);
                if row { h_flex() } else { v_flex() }
                    .relative()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .child(canvas(move |b, _, _| { geom.borrow_mut().insert(sid, b); }, |_, _, _, _| {}).absolute().size_full())
                    .child(first)
                    .child(splitter)
                    .child(second)
                    .into_any_element()
            }
        }
    }

    /// One pane of several, drawn as if it were focused (`in_pane`), but without the live
    /// inputs, focus ring, rename box or marquee unless it is.
    fn render_pane(&mut self, pane: u64, top: bool, caption_width: Option<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Keep a tab and its pane buttons accessible when the last pane gets too narrow
        // to share a row with the three square window controls.
        let below_caption = caption_width.is_some_and(|width| width < px(340.));
        let caption_inset = if caption_width.is_some() && !below_caption { TITLE_BAR_HEIGHT * 3. } else { px(0.) };
        let focused = pane == self.layout.focused;
        let muted = cx.theme().muted_foreground;
        let focused_settings = self.tab().location == Location::Settings;
        let weak = cx.entity().downgrade();
        let body_geom = self.pane_geom.clone();
        let number = self.layout.number(pane);
        self.in_pane(pane, |this| {
            let (is_settings, details) = (this.tab().location == Location::Settings, this.tab().mode == ViewMode::Details);
            let title = this.tab().location.title();
            // Settings has one set of inputs: a second Settings tab shows where it's open.
            let settings_elsewhere = is_settings && !focused && focused_settings;
            let header = (!is_settings && !this.grid().tiles && details).then(|| this.render_header(cx).into_any_element());
            let main = if settings_elsewhere {
                div().p_6().text_sm().text_color(muted).child("Settings is open in the focused pane. Click here to show it in this one.").into_any_element()
            } else if is_settings {
                this.render_settings(window, cx).into_any_element()
            } else {
                this.render_list(window, cx).into_any_element()
            };
            v_flex()
                .id(("pane", pane as usize))
                .role(Role::Region)
                .aria_label(SharedString::from(format!("Pane {number}: {title}{}", if focused { ", focused" } else { "" })))
                .relative()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                // A press anywhere in the pane focuses it before the press is handled, so the
                // tab, row or button pressed acts on this pane. (On the window, in the capture
                // phase: tabs and rows occlude the pane's own hitbox.)
                .child(
                    canvas(
                        |_, _, _| {},
                        move |b, _, window, _| {
                            let weak = weak.clone();
                            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture && b.contains(&ev.position) {
                                    let _ = weak.update(cx, |this, cx| {
                                        // Not for presses on the floating operation cards above it.
                                        let on_cards = this.ops_overlay.get().is_some_and(|o| o.contains(&ev.position));
                                        if this.menu.is_none() && this.modal.is_none() && !on_cards {
                                            this.focus_pane(pane, window, cx)
                                        }
                                    });
                                }
                            });
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                .child(
                    div().relative().flex_shrink_0().pr(caption_inset)
                        .when(below_caption, |d| d.pt(PANE_TAB_HEIGHT))
                        .child(div().min_w_0().overflow_hidden().child(this.render_tab_strip(pane, false, window, cx)))
                        .when(top && !below_caption && !window.is_maximized(), |d| {
                            d.child(div().absolute().top_0().left_0().right(caption_inset).h(px(9.)).occlude())
                        }),
                )
                .child(
                    v_flex()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(canvas(move |b, _, _| body_geom.borrow_mut().entry(pane).or_default().body = b, |_, _, _, _| {}).absolute().size_full())
                        .child(this.render_toolbar(cx))
                        .when(!is_settings, |d| d.child(this.render_banners(cx)))
                        .children(header)
                        .child(main)
                        .child(this.render_status(false, cx))
                        .children(this.dock_overlay(pane, cx)),
                )
                .into_any_element()
        })
    }

    /// The live preview of where a dragged tab would go on pane `pane`: the half it would
    /// split off, the whole pane (added as a tab), or why it can't go there.
    fn dock_overlay(&self, pane: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::panes::Zone;
        let hint = self.dock_hint.as_ref().filter(|h| h.pane == pane && cx.has_active_drag())?;
        if hint.noop || (matches!(hint.zone, Zone::Strip(_)) && hint.blocked.is_none()) {
            return None;
        }
        let theme = cx.theme();
        let (popover, fg, danger) = (theme.popover, theme.foreground, theme.danger);
        let color = if hint.blocked.is_some() { danger } else { accent_color(cx) };
        let (x, y, w, h) = match (hint.blocked, hint.zone) {
            (Some(_), _) | (None, Zone::Center) | (None, Zone::Strip(_)) => (0., 0., 1., 1.),
            (None, Zone::Left) => (0., 0., 0.5, 1.),
            (None, Zone::Right) => (0.5, 0., 0.5, 1.),
            (None, Zone::Top) => (0., 0., 1., 0.5),
            (None, Zone::Bottom) => (0., 0.5, 1., 0.5),
        };
        Some(
            div()
                .absolute()
                .left(relative(x))
                .top(relative(y))
                .w(relative(w))
                .h(relative(h))
                .p_1()
                .child(
                    div()
                        .size_full()
                        .rounded_md()
                        .border_2()
                        .border_color(color)
                        .bg(color.opacity(if hint.blocked.is_some() { 0.08 } else { 0.18 }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .text_xs()
                                .bg(popover)
                                .border_1()
                                .border_color(color)
                                .text_color(fg)
                                .child(hint.label()),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for Explorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, fg, primary, danger, popover) = (theme.background, theme.foreground, theme.primary, theme.danger, theme.popover);
        window.set_window_title(&format!("{} — Folio", self.tab().location.title()));
        // The selection may have changed since the last render.
        self.reset_selection_memo();
        self.scale.set(window.scale_factor());
        self.sync_preview(window, cx);
        set_overlay_open(window, self.menu.is_some() || self.modal.is_some(), cx);

        if self.focus_dialog && self.modal.is_some() {
            self.focus_dialog = false;
            cx.defer_in(window, |this, window, cx| window.focus(&this.dialog_focus, cx));
        }
        if self.focus_conflict && self.modal.is_none() && self.menu.is_none() {
            self.focus_conflict = false;
            cx.defer_in(window, |this, window, cx| window.focus(&this.conflict_focus, cx));
        }
        let hint = cx.has_active_drag().then(|| self.drop_hint.clone()).flatten();
        if !cx.has_active_drag() && self.drop_hint.is_some() {
            self.drop_hint = None;
        }

        let root = v_flex()
            .id("explorer")
            .relative()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::prev_tab))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::go_up))
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::edit_path))
            .on_action(cx.listener(Self::toggle_hidden))
            .on_action(cx.listener(Self::toggle_protected))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::focus_filter))
            .on_action(cx.listener(Self::focus_list))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::extend_next))
            .on_action(cx.listener(Self::extend_prev))
            .on_action(cx.listener(Self::extend_left))
            .on_action(cx.listener(Self::extend_right))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::extend_first))
            .on_action(cx.listener(Self::extend_last))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::extend_page_down))
            .on_action(cx.listener(Self::extend_page_up))
            .on_action(cx.listener(Self::cursor_next))
            .on_action(cx.listener(Self::cursor_prev))
            .on_action(cx.listener(Self::cursor_left))
            .on_action(cx.listener(Self::cursor_right))
            .on_action(cx.listener(Self::cursor_first))
            .on_action(cx.listener(Self::cursor_last))
            .on_action(cx.listener(Self::cursor_page_down))
            .on_action(cx.listener(Self::cursor_page_up))
            .on_action(cx.listener(Self::toggle_cursor_selection))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::clear_selection))
            .on_action(cx.listener(Self::rename_selected))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_permanently))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::properties))
            .on_action(cx.listener(Self::context_menu_key))
            .on_action(cx.listener(Self::shell_menu_key))
            .on_action(cx.listener(Self::completion_next))
            .on_action(cx.listener(Self::completion_prev))
            .on_action(cx.listener(Self::accept_completion))
            .on_action(cx.listener(Self::cancel_edit))
            .on_action(cx.listener(Self::clear_filter))
            .on_action(cx.listener(Self::cancel_rename))
            .on_action(cx.listener(Self::menu_next))
            .on_action(cx.listener(Self::menu_prev))
            .on_action(cx.listener(Self::menu_confirm))
            .on_action(cx.listener(Self::menu_close))
            .on_action(cx.listener(Self::menu_open_sub))
            .on_action(cx.listener(Self::menu_close_sub))
            .on_action(cx.listener(Self::dialog_cancel))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::reopen_closed_tab))
            .on_action(cx.listener(Self::show_history))
            .on_action(cx.listener(Self::tab1))
            .on_action(cx.listener(Self::tab2))
            .on_action(cx.listener(Self::tab3))
            .on_action(cx.listener(Self::tab4))
            .on_action(cx.listener(Self::tab5))
            .on_action(cx.listener(Self::tab6))
            .on_action(cx.listener(Self::tab7))
            .on_action(cx.listener(Self::tab8))
            .on_action(cx.listener(Self::tab_last))
            .on_action(cx.listener(Self::duplicate_tab_action))
            .on_action(cx.listener(Self::cancel_collection_name))
            .on_action(cx.listener(Self::web_field_next))
            .on_action(cx.listener(Self::web_field_prev))
            .on_action(cx.listener(Self::clear_pill_search))
            .on_action(cx.listener(Self::focus_next_pane))
            .on_action(cx.listener(Self::focus_prev_pane))
            .on_action(cx.listener(Self::toggle_preview))
            .on_action(cx.listener(Self::toggle_details_pane))
            .on_action(cx.listener(Self::toggle_command_bar))
            .on_action(cx.listener(Self::view_larger))
            .on_action(cx.listener(Self::view_smaller))
            .on_action(cx.listener(Self::view_details))
            .on_action(cx.listener(Self::view_list))
            .on_action(cx.listener(Self::view_small))
            .on_action(cx.listener(Self::view_medium))
            .on_action(cx.listener(Self::view_large))
            .on_action(cx.listener(Self::next_split_pane))
            .on_action(cx.listener(Self::prev_split_pane))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(Self::split_down))
            .on_action(cx.listener(Self::toggle_maximize_pane))
            .on_action(cx.listener(Self::move_tab_to_next_pane))
            .on_action(cx.listener(Self::move_tab_to_prev_pane))
            .on_action(cx.listener(Self::move_tab_left))
            .on_action(cx.listener(Self::move_tab_right))
            .on_action(cx.listener(Self::layout_single))
            .on_action(cx.listener(Self::layout_side_by_side))
            .on_action(cx.listener(Self::layout_four_panes))
            .on_action(cx.listener(Self::pane_menu_key))
            // Ctrl / Shift pressed or released mid drag (tab or files) updates the preview at once.
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, cx| this.modifiers_changed(ev.modifiers.control, cx)))
            // Escape cancels a tab drag (nothing moves).
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && this.tab_drag.is_some() && cx.has_active_drag() {
                    this.update_tab_drop_hint(None, window, cx);
                    this.update_dock_hint(None, false, cx);
                    this.tab_drag = None;
                    cx.stop_active_drag(window);
                    cx.stop_propagation();
                    this.announce("Tab drag cancelled");
                    cx.notify();
                }
            }))
            // Mouse side buttons (XButton1/2), like Explorer. Registered on the window in the capture
            // phase: a root `on_mouse_down` needs the root hitbox to be hovered, which it isn't over
            // occluding children (tabs, panes, lists), so the buttons only worked in a few spots.
            .child({
                let weak = cx.entity().downgrade();
                canvas(|_, _, _| {}, move |_, _, window, _| {
                    let weak = weak.clone();
                    window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                        if phase != DispatchPhase::Capture {
                            return;
                        }
                        let MouseButton::Navigate(dir) = ev.button else { return };
                        cx.stop_propagation();
                        let _ = weak.update(cx, |this, cx| {
                            if this.menu.is_none() && this.modal.is_none() && this.layout.count() > 1 {
                                let pane = this.layout.leaves().into_iter().filter(|id| this.layout.is_visible(*id)).find(|id| {
                                    this.pane_geom.borrow().get(id).is_some_and(|g| g.strip.contains(&ev.position) || g.body.contains(&ev.position))
                                });
                                if let Some(id) = pane {
                                    this.focus_pane(id, window, cx);
                                }
                            }
                            match dir {
                                NavigationDirection::Back => this.go_back(&Back, window, cx),
                                NavigationDirection::Forward => this.go_forward(&Forward, window, cx),
                            }
                        });
                    });
                })
                .absolute()
                .size_0()
            })
            // Column / sidebar resizing.
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(split) = this.split_drag {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        let b = this.split_geom.borrow().get(&split).copied();
                        let axis = this.split_axis(split);
                        if let (Some(b), Some(axis)) = (b, axis) {
                            let r = match axis {
                                crate::panes::Axis::Row => f32::from(ev.position.x - b.origin.x) / f32::from(b.size.width).max(1.),
                                crate::panes::Axis::Column => f32::from(ev.position.y - b.origin.y) / f32::from(b.size.height).max(1.),
                            };
                            this.resize_split(split, r, cx);
                        }
                    } else {
                        this.end_split_drag(cx);
                    }
                }
                if this.resizing.is_some() {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        this.drag_resize(ev.position.x, cx);
                    } else {
                        this.end_resize(cx);
                    }
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.end_resize(cx);
                this.end_split_drag(cx);
            }))
            // Drag: commit the drop hint and hand off to the shell when leaving the window.
            .on_drag_move::<DraggedItems>(cx.listener(|this, ev: &DragMoveEvent<DraggedItems>, window, cx| {
                this.commit_drop_hint(cx);
                let p = ev.event.position;
                let size = window.viewport_size();
                if std::env::var_os("FOLIO_DEBUG").is_some() {
                    eprintln!("drag move {p:?} viewport {size:?}");
                }
                if p.x < px(0.) || p.y < px(0.) || p.x > size.width || p.y > size.height {
                    let paths = ev.drag(cx).paths.borrow().to_vec();
                    this.drag_out(paths, window, cx);
                }
            }))
            // Tab tear-off: releasing a dragged tab outside the window opens it in a new one.
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, _| this.tab_drag = None))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, window, cx| this.update_tab_drop_hint(None, window, cx)))
            .on_drag_move::<DraggedCollection>(cx.listener(|this, _: &DragMoveEvent<DraggedCollection>, _, cx| this.collection_drag_moved(cx)))
            .on_drag_move::<DraggedPin>(cx.listener(|this, _: &DragMoveEvent<DraggedPin>, _, cx| this.pin_drag_moved(cx)))
            .on_drag_move::<DraggedTab>(cx.listener(|this, ev: &DragMoveEvent<DraggedTab>, window, cx| {
                let id = ev.drag(cx).id;
                if this.tab_drag.replace(id) != Some(id) {
                    cx.notify(); // dim the dragged tab
                }
                let p = ev.event.position;
                let size = window.viewport_size();
                let outside = p.x < px(0.) || p.y < px(0.) || p.x > size.width || p.y > size.height;
                this.update_tab_drop_hint(outside.then_some(p), window, cx);
                this.update_dock_hint((!outside).then_some(p), ev.event.modifiers.control, cx);
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    let p = ev.position;
                    let size = window.viewport_size();
                    let outside = p.x < px(0.) || p.y < px(0.) || p.x > size.width || p.y > size.height;
                    this.update_tab_drop_hint(None, window, cx);
                    // Only a release outside the window ends here. Over the tabs this fires too
                    // (they occlude the root), and the tab must stay known for the strip drop.
                    if outside
                        && cx.has_active_drag()
                        && let Some(id) = this.tab_drag.take()
                    {
                        this.dock_hint = None;
                        this.tear_off_tab(id, p, window, cx);
                    }
                }),
            )
            .on_drag_move::<ExternalPaths>(cx.listener(|this, _: &DragMoveEvent<ExternalPaths>, _, cx| this.commit_drop_hint(cx)))
            .on_drag_move::<DraggedFolder>(cx.listener(|this, _: &DragMoveEvent<DraggedFolder>, _, cx| this.commit_drop_hint(cx)));

        // A tab drag of this window ended while a place was marked: move the tab there.
        // Checked here, after the drag is over, rather than on the release itself, so it works
        // wherever the pointer was let go (over a tab, a gap, or just below the strip).
        if !cx.has_active_drag() && self.tab_drop_pending() {
            cx.defer_in(window, |this, window, cx| this.commit_dock(window, cx));
        }
        let root = if self.layout.count() > 1 {
            self.render_workspace(root, window, cx)
        } else {
            self.render_single(root, window, cx)
        };
        root
            .when_some(hint, |d, h| {
                d.child(
                    deferred(
                        div()
                            .absolute()
                            .left(h.position.x + px(20.))
                            // Below the drag chip (DragChip::render).
                            .top(h.position.y + px(38.))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_xs()
                            .bg(popover)
                            .border_1()
                            .border_color(if h.ok { primary } else { danger })
                            .text_color(fg)
                            .shadow_md()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(icon(if h.ok { "icons/folder-input.svg" } else { "icons/circle-x.svg" }).xsmall().text_color(if h.ok { fg } else { danger }))
                                    .child(h.text),
                            ),
                    )
                    .with_priority(20),
                )
            })
            .children(self.render_menu(window, cx))
            .children(self.render_modal(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;

    #[test]
    fn middle_ellipsis_keeps_drive_and_last_folders() {
        assert_eq!(middle_ellipsis(r"C:\short", 20), r"C:\short");
        let long = r"C:\Users\omiso\AppData\Local\Temp\claude\240ac6459a67eddc\scratchpad\fx\Backup";
        let cut = middle_ellipsis(long, 40);
        assert!(cut.chars().count() <= 40, "{cut}");
        assert!(cut.starts_with(r"C:\Users\"), "{cut}");
        assert!(cut.ends_with(r"\fx\Backup"), "{cut}");
        assert!(cut.contains('…'));
    }

    #[test]
    fn size_with_bytes_groups_digits_only_when_useful() {
        assert_eq!(fs::size_with_bytes(29), "29 bytes");
        assert_eq!(fs::size_with_bytes(1_258_291), "1.20 MB (1,258,291 bytes)");
    }

    #[test]
    fn animated_frames_loop_with_time_left() {
        let ms = std::time::Duration::from_millis;
        let delays = [ms(100), ms(50), ms(200)];
        assert_eq!(frame_at(&delays, ms(0)), (0, ms(100)));
        assert_eq!(frame_at(&delays, ms(99)), (0, ms(1)));
        assert_eq!(frame_at(&delays, ms(100)), (1, ms(50)));
        assert_eq!(frame_at(&delays, ms(170)), (2, ms(180)));
        assert_eq!(frame_at(&delays, ms(350 + 120)), (1, ms(30)), "loops");
        assert_eq!(frame_at(&[], ms(5)).0, 0);
    }
}
