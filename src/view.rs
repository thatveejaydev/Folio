//! Rendering for the Explorer window.

use std::path::{Path, PathBuf};

use gpui_kit::component::input::Input;
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::explorer::MenuItem;
use crate::explorer::*;
use crate::fs::{self, Entry, Location, SortKey};
use crate::icons::{self, Source};
use crate::media;
use crate::ops::{Kind, Outcome, Resolution};
use crate::prefs::{Prefs, ViewMode};
use crate::shell::{Special, Stock};
use crate::win;

fn icon(path: &'static str) -> Icon {
    Icon::new(IconName::File).path(path)
}

fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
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

/// A tab being dragged to a new position.
#[derive(Clone)]
pub struct DraggedTab {
    pub ix: usize,
    pub title: String,
}

/// A pinned folder being dragged to a new position.
#[derive(Clone)]
pub struct DraggedPin {
    pub ix: usize,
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

    /// A focusable, labelled button with a visible keyboard focus ring.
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
        let theme = cx.theme();
        let (hover, ring) = (theme.list_hover, theme.ring);
        h_flex()
            .id(id.into())
            .focusable()
            .tab_stop(enabled)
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
            .tooltip(tip(a11y.to_string()))
            .on_click(cx.listener(move |this, ev, window, cx| {
                if enabled {
                    on_click(this, ev, window, cx)
                }
            }))
    }

    /// Makes an element accept dropped items (from Ferrule or other apps) into `dest`.
    fn drop_target(&self, el: Stateful<Div>, dest: PathBuf, cx: &mut Context<Self>) -> Stateful<Div> {
        self.drop_target_styled(el, dest, true, cx)
    }

    fn drop_target_styled(&self, el: Stateful<Div>, dest: PathBuf, highlight: bool, cx: &mut Context<Self>) -> Stateful<Div> {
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
                let paths = ev.drag(cx).paths.clone();
                this.hover_drop(&paths, &d1, ev.event.position, false);
            }
        }))
        .on_drag_move::<ExternalPaths>(cx.listener(move |this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let paths = ev.drag(cx).paths().to_vec();
                this.hover_drop(&paths, &d2, ev.event.position, true);
            }
        }))
        .on_drop(cx.listener(move |this, d: &DraggedItems, _, cx| this.drop_on(d.paths.clone(), d3.clone(), false, cx)))
        .on_drop(cx.listener(move |this, p: &ExternalPaths, _, cx| this.drop_on(p.paths().to_vec(), d4.clone(), true, cx)))
    }

    // ---- title bar & tabs -------------------------------------------------------------------

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (active_bg, hover_bg, fg, muted, ring, drop_bg) =
            (theme.tab_active, theme.list_hover, theme.foreground, theme.muted_foreground, theme.ring, theme.drop_target);
        let count = self.tabs.len();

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
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let is_active = ix == self.active;
                let title = tab.location.title();
                let full = match &tab.location {
                    Location::Dir(p) => p.display().to_string(),
                    Location::Search { root, query } => format!("Search for “{query}” in {}", root.display()),
                    other => other.title(),
                };
                let shortcut = if ix < 8 { format!(" (Ctrl+{})", ix + 1) } else { String::new() };
                let tab_icon: AnyElement = if tab.show_loading() {
                    icon("icons/loader-circle.svg").small().flex_shrink_0().into_any_element()
                } else {
                    self.native(location_source(&tab.location), 16., location_fallback(&tab.location), muted)
                };
                let drag = DraggedTab { ix, title: title.clone() };
                let el = h_flex()
                    .id(("tab", ix))
                    .focusable()
                    .tab_stop(true)
                    .role(Role::Tab)
                    .aria_selected(is_active)
                    .aria_label(SharedString::from(format!("{title}, tab {} of {count}", ix + 1)))
                    .aria_position_in_set(ix + 1)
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
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(move |s| s.border_color(ring))
                    .text_color(if is_active { fg } else { muted })
                    .when(is_active, |d| d.bg(active_bg))
                    .when(!is_active, |d| d.hover(move |d| d.bg(hover_bg)))
                    .tooltip(tip(format!("{full}{shortcut}\nDrag to reorder · middle-click to close · right-click for more")))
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
                    .on_drag(drag, |d: &DraggedTab, _, _, cx: &mut App| cx.new(|_| DragChip { text: format!("Move tab “{}”", d.title) }))
                    .drag_over::<DraggedTab>(move |s, _, _, _| s.bg(drop_bg))
                    .on_drop(cx.listener(move |this, d: &DraggedTab, _, cx| this.move_tab(d.ix, ix, cx)))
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
                    );
                match tab.location.dir() {
                    Some(d) => self.drop_target(el, d.to_path_buf(), cx),
                    None => el,
                }
            }));

        h_flex()
            .h_full()
            // The title bar's container doesn't shrink below its content's min width, so a zero
            // preferred width keeps the tabs from pushing it out of the window; flex_1 then
            // grows this to the space actually available, and the tabs shrink to fit.
            .w_0()
            .flex_1()
            .min_w_0()
            // Keep a strip of bare title bar before the window controls to grab and drag.
            .pr(px(48.))
            .items_end()
            .gap_1()
            .child(strip)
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
    }

    // ---- toolbar ------------------------------------------------------------------------------

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.tab();
        let (can_back, can_fwd, can_up) = (!tab.back.is_empty(), !tab.forward.is_empty(), tab.location.parent().is_some());
        let theme = cx.theme();
        let (border, muted, hover, input_bg, popover, active) =
            (theme.border, theme.muted_foreground, theme.list_hover, theme.secondary, theme.popover, theme.list_active);

        let address: AnyElement = if self.editing_path {
            div().key_context("PathBar").flex_1().child(Input::new(&self.path_input).appearance(false)).into_any_element()
        } else {
            let mut crumbs: Vec<(String, Location)> = vec![("This PC".into(), Location::ThisPc)];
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
                Location::ThisPc => {}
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
                    .tab_stop(true)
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
                    Some(d) => self.drop_target(crumb, d.to_path_buf(), cx),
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
                            .tab_stop(true)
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
            row.into_any_element()
        };

        let completions = (self.editing_path && !self.completions.is_empty()).then(|| {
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
            .child(
                h_flex()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h(px(32.))
                    .ml_2()
                    .px_2()
                    .gap_1()
                    .text_sm()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(input_bg)
                    .child(address)
                    .child(
                        self.button("ancestors", Some("icons/chevron-down.svg"), None, "Parent folders", true, cx, |this, ev, w, cx| {
                            let items = this.crumbs_menu();
                            this.open_menu("Parent folders", ev.position(), items, w, cx);
                        })
                        .h(px(26.)),
                    )
                    .children(completions),
            )
            .child(
                v_flex()
                    .w(px(280.))
                    .flex_shrink_0()
                    .child(
                        h_flex()
                            .key_context("FilterBox")
                            .h(px(32.))
                            .px_2()
                            .gap_1()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .bg(input_bg)
                            .child(icon(if in_search { "icons/list-filter.svg" } else { "icons/search.svg" }).small().text_color(muted))
                            .child(div().flex_1().child(Input::new(&self.filter_input).appearance(false)))
                            .when(filtering, |d| {
                                d.child(
                                    self.button("clear-filter", Some("icons/x.svg"), None, "Clear filter (Esc)", true, cx, |this, _, w, cx| {
                                        this.clear_filter(&ClearFilter, w, cx)
                                    })
                                    .h(px(24.)),
                                )
                            }),
                    )
                    .when(!scope_hint.is_empty(), |d| {
                        d.child(div().absolute().top(px(37.)).text_xs().text_color(muted).whitespace_nowrap().child(scope_hint))
                    }),
            )
    }

    fn render_command_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_dir = self.tab().location.dir().is_some();
        let sel = self.selected_entries();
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
            .border_b_1()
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
            .child(self.button("cmd-history", Some("icons/list-ordered.svg"), None, "Operation history (Ctrl+Shift+H)", true, cx, |this, _, w, cx| {
                this.show_history(&ShowHistory, w, cx)
            }))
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
            .when(has_dir, |d| {
                d.child(self.button("cmd-terminal", Some("icons/square-terminal.svg"), None, "Open in Terminal", true, cx, |this, _, _, _| {
                    if let Some(dir) = this.tab().location.dir().map(Path::to_path_buf) {
                        this.open_terminal(dir);
                    }
                }))
            })
            .child(self.button("cmd-props", Some("icons/info.svg"), Some("Properties"), "Properties (Alt+Enter)", true, cx, |this, _, w, cx| this.properties(&Properties, w, cx)))
            .child(self.button("cmd-window", Some("icons/app-window.svg"), None, "New window (Ctrl+N)", true, cx, |this, _, w, cx| this.new_window(&NewWindow, w, cx)))
            .child(self.button("cmd-more", Some("icons/ellipsis.svg"), None, "More", true, cx, |this, ev, w, cx| {
                let items = if this.tab().selected.is_empty() { this.background_menu(cx) } else { this.item_menu(cx) };
                this.open_menu("More", ev.position(), items, w, cx);
            }))
    }

    fn render_banners(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (danger, info, muted, warning, border, fg) = (theme.danger, theme.info, theme.muted_foreground, theme.warning, theme.border, theme.foreground);
        let tab = self.tab();
        let mut col = v_flex().flex_shrink_0();
        if let Some(n) = &self.notice {
            let color = if n.error { danger } else { info };
            col = col.child(
                h_flex()
                    .id("notice")
                    .role(if n.error { Role::Alert } else { Role::Status })
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .text_sm()
                    .bg(color.opacity(0.15))
                    .border_b_1()
                    .border_color(color.opacity(0.4))
                    .child(icon(if n.error { "icons/triangle-alert.svg" } else { "icons/info.svg" }).small().text_color(color))
                    .child(div().flex_1().whitespace_normal().child(n.text.clone()))
                    .child(self.button("dismiss-notice", Some("icons/x.svg"), None, "Dismiss", true, cx, |this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            );
        }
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
        let (bg, border, muted, bar_bg, bar_fg, warn, hover, ring, accent, drop_bg) = (
            theme.sidebar,
            theme.sidebar_border,
            theme.muted_foreground,
            theme.secondary,
            theme.primary,
            theme.danger,
            theme.list_hover,
            theme.ring,
            theme.primary,
            theme.drop_target,
        );
        let width = cx.global::<Prefs>().sidebar_width;
        let has_pins = !cx.global::<Prefs>().pins.is_empty();
        let heading = |text: &'static str| div().px_3().pt_3().pb_1().text_xs().text_color(muted).child(text);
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
            .p_2()
            .gap_0p5()
            .overflow_y_scroll()
            .bg(bg)
            .on_action(cx.listener(Self::sidebar_next))
            .on_action(cx.listener(Self::sidebar_prev))
            .on_action(cx.listener(Self::sidebar_open))
            .on_action(cx.listener(Self::sidebar_expand))
            .on_action(cx.listener(Self::sidebar_collapse))
            .on_action(cx.listener(Self::pin_up))
            .on_action(cx.listener(Self::pin_down));

        let mut pinned_heading = false;
        for (i, t) in targets.into_iter().enumerate() {
            match t.kind {
                SidebarKind::Pin if !pinned_heading => {
                    col = col.child(heading("Pinned"));
                    pinned_heading = true;
                }
                SidebarKind::RecycleBin => {
                    if !has_pins {
                        col = col.child(heading("Pinned")).child(div().px_3().text_xs().text_color(muted).child("Right-click a folder → Pin to sidebar"));
                    }
                    col = col.child(div().h(px(6.)));
                }
                SidebarKind::ThisPc => col = col.child(heading("Drives")),
                _ => {}
            }
            let is_current = t.location == current;
            let is_cursor = focused && i == self.sidebar_cursor;
            let expanded = match &t.location {
                Location::Dir(p) => self.tree.get(p).is_some_and(|n| n.expanded),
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
            let source = match &drive {
                Some(d) => Some(icons::drive_source(d)),
                None => location_source(&t.location),
            };
            let fallback = match t.kind {
                SidebarKind::Home => "icons/house.svg",
                _ => location_fallback(&t.location),
            };
            let tooltip = match (&t.location, &drive) {
                (_, Some(d)) => format!("{}\n{}", d.display_name(), d.status_text()),
                (Location::Dir(p), _) => p.display().to_string(),
                (l, _) => l.title(),
            };
            let missing = matches!(t.kind, SidebarKind::Pin) && matches!(&t.location, Location::Dir(p) if fs::unc_server(p).is_none() && !p.exists());
            let loc = t.location.clone();
            let chevron: AnyElement = if t.tree {
                let p = t.location.dir().map(Path::to_path_buf);
                div()
                    .id(("tree-toggle", i))
                    .role(Role::Button)
                    .aria_label(if expanded { "Collapse" } else { "Expand" })
                    .w(px(16.))
                    .flex_shrink_0()
                    .rounded_sm()
                    .hover(move |d| d.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(p) = p.clone() {
                            this.toggle_tree(p, cx);
                        }
                    }))
                    .child(icon(if loading { "icons/loader-circle.svg" } else if expanded { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }).xsmall().text_color(muted))
                    .into_any_element()
            } else {
                div().w(px(16.)).flex_shrink_0().into_any_element()
            };
            let mut row = h_flex()
                .id(("side", i))
                .role(Role::TreeItem)
                .aria_label(SharedString::from(if is_current { format!("{}, current location", t.label) } else { t.label.clone() }))
                .aria_selected(is_current)
                .when(t.tree, |d| d.aria_expanded(expanded))
                .h(px(28.))
                .pl(px(4. + t.depth as f32 * 14.))
                .pr_2()
                .gap_1p5()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .border_1()
                .border_color(if is_cursor { ring } else { transparent_black() })
                .when(is_current, |d| d.bg(hover).font_weight(FontWeight::SEMIBOLD))
                .when(!is_current, |d| d.hover(move |d| d.bg(hover)))
                .when(missing || drive.as_ref().is_some_and(|d| !d.connected), |d| d.opacity(0.55))
                .tooltip(tip(tooltip))
                .on_click(cx.listener({
                    let loc = loc.clone();
                    move |this, _, window, cx| {
                        this.sidebar_cursor = i;
                        this.navigate(loc.clone(), window, cx)
                    }
                }))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener({
                        let loc = loc.clone();
                        move |this, _, _, cx| this.open_tab_background(loc.clone(), cx)
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let loc = loc.clone();
                        let kind = t.kind;
                        move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let items = this.sidebar_menu(&loc, kind, cx);
                            this.open_menu("Navigation item", ev.position, items, window, cx);
                        }
                    }),
                )
                // A bar marks the current location (not only color).
                .child(div().w(px(3.)).h(px(16.)).rounded_full().flex_shrink_0().when(is_current, |d| d.bg(accent)))
                .child(chevron)
                .child(self.native(source, 16., fallback, muted))
                .child(div().flex_1().min_w_0().truncate().child(t.label.clone()));
            if let Some(pin) = t.pin {
                let title = t.label.clone();
                row = row
                    .on_drag(DraggedPin { ix: pin, title }, |d: &DraggedPin, _, _, cx: &mut App| cx.new(|_| DragChip { text: format!("Move “{}”", d.title) }))
                    .drag_over::<DraggedPin>(move |s, _, _, _| s.bg(drop_bg))
                    .on_drop(cx.listener(move |this, d: &DraggedPin, _, cx| this.move_pin(d.ix, pin, cx)));
            }
            let row = match t.location.dir() {
                Some(d) if drive.as_ref().is_none_or(|d| d.connected) => self.drop_target(row, d.to_path_buf(), cx),
                _ => row,
            };
            let mut item = v_flex().child(row);
            if let Some(d) = &drive {
                if let Some(u) = d.usage() {
                    item = item.child(
                        div()
                            .ml(px(40.))
                            .mr_3()
                            .mb_1()
                            .h(px(3.))
                            .rounded_full()
                            .bg(bar_bg)
                            .child(div().h_full().rounded_full().w(relative(u.clamp(0.0, 1.0))).bg(if u > 0.9 { warn } else { bar_fg })),
                    );
                }
                if !d.connected {
                    item = item.child(div().pl(px(40.)).text_xs().text_color(muted).child(d.status_text()));
                }
            }
            col = col.child(item);
        }
        col = col.child(heading("Network"));
        col = col.child(
            self.button("browse-server", Some("icons/network.svg"), Some("Open a server…"), "Type \\\\server to list its shared folders", true, cx, |this, _, w, cx| {
                this.edit_path(&EditPath, w, cx);
                this.path_input.update(cx, |s, cx| s.set_value("\\\\", w, cx));
            })
            .px_3()
            .text_color(muted),
        );

        let settings = self
            .button("open-settings", Some("icons/settings.svg"), Some("Settings"), "Open Settings", true, cx, |this, _, w, cx| {
                this.open_settings(w, cx)
            })
            .w_full()
            .px_3()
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
                .hover(|d| d.bg(gpui_kit::blue().opacity(0.3)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.start_resize(ResizeTarget::Sidebar, ev.position.x, cx)
                    }),
                ),
        )
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let mut content = v_flex()
            .w_full()
            .max_w(px(560.))
            .gap_1()
            .child(div().mb_3().text_xl().font_weight(FontWeight::SEMIBOLD).child("Settings"));

        for (i, item) in self.settings_items(cx).into_iter().enumerate() {
            match item {
                MenuItem::Separator => {
                    content = content.child(div().h(px(1.)).my_2().bg(border));
                }
                MenuItem::Action { label, enabled, checked, handler, .. } => {
                    if !enabled && checked != Some(true) {
                        continue;
                    }
                    let row = self.button(("setting", i), None, None, &label, enabled, cx, move |this, _, w, cx| {
                        handler(this, w, cx)
                    });
                    content = content.child(
                        row.w_full()
                            .when_some(checked, |d, selected| d.aria_selected(selected))
                            .child(div().w(px(16.)).flex_shrink_0().when(checked == Some(true), |d| d.child(icon("icons/check.svg").xsmall())))
                            .child(div().min_w_0().truncate().child(label)),
                    );
                }
            }
        }
        div()
            .id("settings-page")
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .child(content)
    }

    // ---- file list ---------------------------------------------------------------------------------

    /// The Details columns actually shown at the current width.
    fn columns(&self, cx: &App) -> Columns {
        let p = cx.global::<Prefs>();
        let loc = &self.tab().location;
        let wanted = Columns {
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

        let column = |id: &'static str, label: &'static str, key: SortKey, resize: Option<ResizeTarget>, cx: &mut Context<Self>| {
            let state = if sort == key { if asc { ", sorted ascending" } else { ", sorted descending" } } else { "" };
            h_flex()
                .id(id)
                .relative()
                .focusable()
                .tab_stop(true)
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
                            .left(px(-3.))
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
            .text_xs()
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
            .when(cols.checkbox, |d| d.child(self.checkbox("check-all", all_selected, "Select all".into(), cx, |this, _, cx| this.toggle_all(cx))))
            .child(column("col-name", "Name", SortKey::Name, None, cx).flex_1().min_w(px(NAME_MIN - 40.)).pl(px(26.)))
            .when_some(cols.folder, |d, w| {
                d.child(column("col-folder", if in_bin { "Original location" } else { "Folder" }, SortKey::Folder, Some(ResizeTarget::Folder), cx).w(px(w)).flex_shrink_0())
            })
            .when_some(cols.date, |d, w| {
                d.child(column("col-date", if in_bin { "Date deleted" } else { "Date modified" }, SortKey::Modified, Some(ResizeTarget::Date), cx).w(px(w)).flex_shrink_0())
            })
            .when_some(cols.kind, |d, w| d.child(column("col-type", "Type", SortKey::Kind, Some(ResizeTarget::Type), cx).w(px(w)).flex_shrink_0()))
            .when_some(cols.size, |d, w| d.child(column("col-size", "Size", SortKey::Size, Some(ResizeTarget::Size), cx).w(px(w)).flex_shrink_0().justify_end()))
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
        el.on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
            cx.stop_propagation();
            this.click_row(ix, ev, window, cx);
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

    /// Makes the name part of an item draggable (the rest of a row starts box selection).
    fn drag_source(&self, el: Stateful<Div>, entry: &Entry, selected: bool, selection: &[PathBuf], renaming: bool) -> Stateful<Div> {
        if !entry.is_real() || renaming {
            return el;
        }
        let paths = if selected { selection.to_vec() } else { vec![entry.path.clone()] };
        let n = paths.len();
        let chip = if n == 1 { entry.name.clone() } else { format!("{n} items") };
        el.on_drag(DraggedItems { paths }, move |_, _, _, cx: &mut App| cx.new(|_| DragChip { text: chip.clone() }))
    }

    fn rename_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let danger = cx.theme().danger;
        let err = self.renaming.as_ref().and_then(|r| r.error.clone());
        v_flex()
            .key_context("RenameBox")
            .flex_1()
            .min_w(px(120.))
            .relative()
            .child(Input::new(&self.rename_input).small())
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
        let renaming = self.renaming.as_ref().is_some_and(|r| r.path == entry.path);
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
        let show_ext = cx.global::<Prefs>().show_extensions;
        let cols = self.columns(cx);
        let total = self.tab().entries.len();
        let selection = self.selected_paths();
        let (entry, selected, is_cursor, renaming, dimmed) = self.row_state(ix, cx);
        let name_cell: AnyElement = if renaming {
            self.rename_box(cx)
        } else {
            let el = h_flex()
                .id(("name", ix))
                .min_w_0()
                .flex_shrink(1.)
                .gap_2()
                .child(self.entry_image(&entry, 16., false, muted))
                .child(div().min_w_0().truncate().child(entry.display_name(show_ext).to_string()));
            self.drag_source(el, &entry, selected, &selection, renaming).into_any_element()
        };
        let accepts_drop = entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none();
        let content = h_flex()
            .id("detail-row-content")
            .w_full()
            .h(px(ROW_HEIGHT - HIGHLIGHT_GAP))
            .px_2()
            .text_sm()
            .rounded_md()
            .border_1()
            .border_color(if is_cursor { ring } else { transparent_black() })
            .when(selected, |d| d.bg(hover))
            .when(!selected, |d| d.group_hover(ROW_GROUP, move |d| d.bg(hover)))
            .when(accepts_drop, |d| {
                d.group_drag_over::<DraggedItems>(ROW_GROUP, move |s| s.bg(drop_bg).border_color(ring))
                    .group_drag_over::<ExternalPaths>(ROW_GROUP, move |s| s.bg(drop_bg).border_color(ring))
            })
            .when(cols.checkbox, |d| {
                d.child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, move |this, w, cx| this.toggle_item(ix, w, cx)))
            })
            .child(h_flex().flex_1().min_w_0().px_2().when(dimmed, |d| d.opacity(0.55)).child(name_cell).child(div().flex_1()))
            .when_some(cols.folder, |d, w| {
                let f = entry.folder.clone().unwrap_or_default();
                d.child(div().id(("folder", ix)).w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(f))
            })
            .when_some(cols.date, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(entry.modified_text())))
            .when_some(cols.kind, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_color(muted).child(entry.kind.clone())))
            .when_some(cols.size, |d, w| d.child(div().w(px(w)).flex_shrink_0().px_2().truncate().text_right().text_color(muted).child(entry.size_text())));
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
            .when(accepts_drop, |d| self.drop_target_styled(d, entry.path.clone(), false, cx))
    }

    fn list_line(&mut self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, muted, ring) = (theme.list_hover, theme.muted_foreground, theme.ring);
        let show_ext = cx.global::<Prefs>().show_extensions;
        let checkbox = cx.global::<Prefs>().show_checkboxes;
        let total = self.tab().entries.len();
        let selection = self.selected_paths();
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
            self.drag_source(el, &entry, selected, &selection, renaming).into_any_element()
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
            .text_sm()
            .when(checkbox, |d| d.child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, move |this, w, cx| this.toggle_item(ix, w, cx))))
            .child(name)
            .child(div().flex_1());
        row = self.item_events(row, ix, &entry, cx);
        if entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none() {
            row = self.drop_target(row, entry.path.clone(), cx);
        }
        row
    }

    fn icon_cell(&mut self, ix: usize, grid: Grid, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (hover, muted, ring) = (theme.list_hover, theme.muted_foreground, theme.ring);
        let prefs = cx.global::<Prefs>();
        let (show_ext, checkbox, thumbs) = (prefs.show_extensions, prefs.show_checkboxes, prefs.show_thumbnails);
        let total = self.tab().entries.len();
        let selection = self.selected_paths();
        let (entry, selected, is_cursor, renaming, dimmed) = self.row_state(ix, cx);
        let small = grid.mode == ViewMode::SmallIcons;
        let label: AnyElement = if renaming {
            self.rename_box(cx)
        } else {
            let text = entry.display_name(show_ext).to_string();
            if small {
                div().min_w_0().truncate().child(text).into_any_element()
            } else {
                div().w_full().text_center().line_clamp(2).text_xs().child(text).into_any_element()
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
        let inner = self.drag_source(inner, &entry, selected, &selection, renaming);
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
            .text_sm()
            .child(inner)
            .when(checkbox, |d| {
                d.child(div().absolute().top(px(6.)).left(px(6.)).child(self.checkbox(("check", ix), selected, format!("Select {}", entry.name), cx, move |this, w, cx| this.toggle_item(ix, w, cx))))
            });
        cell = self.item_events(cell, ix, &entry, cx);
        if entry.is_dir && !selected && entry.drive.as_ref().is_none_or(|d| d.connected) && entry.original.is_none() {
            cell = self.drop_target(cell, entry.path.clone(), cx);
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
        self.list_focus_visible.set(window.last_input_was_keyboard() && self.list_focus.contains_focused(window, cx));
        let grid = self.grid();
        let ai = self.active;
        self.tabs[ai].cols = grid.cols;
        // Where the name column ends in Details (box selection starts past the name text).
        let cols = self.columns(cx);
        let width = f32::from(self.list_bounds.get().size.width);
        let fixed: f32 = [cols.folder, cols.date, cols.kind, cols.size].iter().flatten().sum();
        self.name_end.set((width - PAD_X - 8. - fixed).max(NAME_MIN));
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
                    d.p_6().text_sm().text_color(muted).whitespace_normal().child(self.empty_text())
                })
                .into_any_element()
        } else {
            let scroll = tab.scroll.clone();
            let rows = grid.rows(count);
            let marquee = self.marquee.as_ref().filter(|m| m.active).map(|m| m.rect());
            let offset_y = tab.scroll_offset().y;
            div()
                .relative()
                .size_full()
                .child(
                    uniform_list("files", rows, cx.processor(|this, range, window, cx| this.render_rows(range, window, cx)))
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
        let list = div()
            .id("file-list")
            .key_context(LIST_CONTEXT)
            .track_focus(&self.list_focus)
            .role(Role::ListBox)
            .aria_label(SharedString::from(label))
            .relative()
            .flex_1()
            .min_h_0()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| this.type_to_select(ev, window, cx)))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| this.click_background(ev, window, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    if this.renaming.is_none() && this.marquee_allowed(ev.position) {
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
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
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
                        window.on_mouse_event(move |ev: &ScrollEvent, phase, _window, cx| {
                            if phase == DispatchPhase::Capture && ev.modifiers.control && !ev.modifiers.shift && bounds.contains(&ev.position) {
                                let delta = ev.delta;
                                let _ = weak.update(cx, |this, cx| this.ctrl_wheel(delta, cx));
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
            Some(d) => self.drop_target_styled(list, d, false, cx),
            None => list,
        }
    }

    fn render_ops(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, bar_bg, bar_fg, danger, success) =
            (theme.border, theme.muted_foreground, theme.secondary, theme.primary, theme.danger, theme.success);
        v_flex().flex_shrink_0().children(self.ops.iter().map(|e| {
            let id = e.op.id;
            let s = &e.status;
            let running = e.finished_at.is_none();
            let fraction = s.fraction();
            let detail = if s.conflict.is_some() {
                "Waiting for your choice…".to_string()
            } else if s.preparing {
                "Calculating size…".to_string()
            } else if s.total_bytes > 0 {
                format!("{}% · {} of {} · {}", (fraction * 100.0) as u32, fs::format_size(s.done_bytes), fs::format_size(s.total_bytes), s.current)
            } else {
                format!("{} of {} · {}", s.done_items, s.total_items, s.current)
            };
            let (summary, problems) = e.summary.clone().unwrap_or_default();
            let restorable = !running && e.op.kind == Kind::Recycle && s.results.iter().any(|r| r.outcome == Outcome::Done);
            v_flex()
                .id(("op", id as usize))
                .role(if running { Role::ProgressIndicator } else { Role::Status })
                .aria_label(SharedString::from(if running { format!("{}: {detail}", e.op.label()) } else { summary.clone() }))
                .when(running, |d| d.aria_numeric_value((fraction * 100.0) as f64))
                .px_3()
                .py_2()
                .gap_1()
                .text_sm()
                .border_t_1()
                .border_color(border)
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            icon(if running {
                                "icons/loader-circle.svg"
                            } else if problems {
                                "icons/triangle-alert.svg"
                            } else {
                                "icons/circle-check.svg"
                            })
                            .small()
                            .text_color(if running { muted } else if problems { danger } else { success }),
                        )
                        .child(div().flex_1().truncate().child(if running { e.op.label() } else { summary.clone() }))
                        .when(running, |d| {
                            d.child(self.button(("op-cancel", id as usize), Some("icons/circle-stop.svg"), Some("Cancel"), "Cancel this operation", true, cx, move |this, _, _, cx| this.cancel_op(id, cx)))
                        })
                        .when(!running && problems, |d| {
                            d.child(self.button(("op-details", id as usize), Some("icons/list.svg"), Some("Details"), "Show what happened to each item", true, cx, move |this, _, w, cx| this.show_results(id, w, cx)))
                        })
                        .when(restorable, |d| {
                            d.child(self.button(("op-restore", id as usize), Some("icons/rotate-ccw.svg"), Some("Restore"), "Put these items back where they were", true, cx, move |this, _, _, cx| this.restore_op(id, cx)))
                        })
                        .when(!running && e.op.kind == Kind::Recycle, |d| {
                            d.child(self.button(("op-bin", id as usize), Some("icons/trash.svg"), Some("Recycle Bin"), "Open the Recycle Bin", true, cx, |this, _, w, cx| {
                                this.open_tab_at(Location::RecycleBin, w, cx)
                            }))
                        })
                        .when(!running, |d| {
                            d.child(self.button(("op-dismiss", id as usize), Some("icons/x.svg"), None, "Dismiss", true, cx, move |this, _, _, cx| this.dismiss_op(id, cx)))
                        }),
                )
                .when(running, |d| {
                    d.child(div().h(px(4.)).w_full().rounded_full().bg(bar_bg).child(div().h_full().rounded_full().bg(bar_fg).w(relative(if s.preparing { 0.02 } else { fraction.max(0.02) }))))
                        .child(div().text_xs().text_color(muted).truncate().child(detail))
                })
        }))
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.tab();
        let theme = cx.theme();
        let n = tab.entries.len();
        let mut text = if n == 0 && tab.all.is_empty() && tab.loading && !matches!(tab.location, Location::Search { .. }) {
            String::new()
        } else {
            format!("{n} item{}", if n == 1 { "" } else { "s" })
        };
        if n != tab.all.len() {
            text = format!("{n} of {} items shown (filtered)", tab.all.len());
        }
        if let Some(sel) = self.selection_summary() {
            text.push_str(&format!("   ·   {sel}"));
        }
        h_flex()
            .h(px(26.))
            .px_4()
            .gap_4()
            .flex_shrink_0()
            .text_xs()
            .text_color(theme.muted_foreground)
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_shrink_0().child(text))
            // Screen-reader only: kept in the accessibility tree but not drawn.
            .child(LiveRegion::new("announcer", self.announcement.clone()).flex_1().min_w_0().truncate()
                .text_color(theme.muted_foreground.opacity(0.)))
    }

    // ---- preview & details panes ---------------------------------------------------------------

    fn render_side_pane(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prefs = cx.global::<Prefs>().clone();
        if !prefs.preview_pane && !prefs.details_pane {
            return None;
        }
        let theme = cx.theme();
        let border = theme.border;
        let width = prefs.pane_width.clamp(220., 640.);
        let body = if prefs.preview_pane {
            self.render_preview_body(None, cx)
        } else {
            self.details_body(&self.selected_entries(), cx)
        };
        let title = if prefs.preview_pane { "Preview" } else { "Details" };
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
                        .child(self.button("pane-close", Some("icons/x.svg"), None, if prefs.preview_pane { "Hide preview (Alt+P)" } else { "Hide details (Alt+Shift+P)" }, true, cx, |this, _, w, cx| {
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

    fn render_preview_body(&self, scroll: Option<&ScrollHandle>, cx: &mut Context<Self>) -> AnyElement {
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
        match &preview.content {
            PreviewContent::Loading => div().id("preview-loading").role(Role::Status).aria_label("Loading preview").text_sm().text_color(muted).child("Loading preview…").into_any_element(),
            PreviewContent::Message(message) => div().id("preview-message").role(Role::Status).aria_label(SharedString::from(message.clone())).text_sm().text_color(muted).whitespace_normal().child(message.clone()).into_any_element(),
            PreviewContent::Image { image, .. } => div()
                .id("preview-image")
                .role(Role::Image)
                .aria_label("Image preview")
                .size_full()
                .child(img(image.clone()).size_full().object_fit(ObjectFit::Contain))
                .into_any_element(),
            PreviewContent::Thumbnail | PreviewContent::Media(_) => {
                let playable = matches!(preview.content, PreviewContent::Media(_));
                let thumb = icons::thumb_source(entry);
                let dev = icons::bucket(256. * self.scale.get());
                let image = thumb.clone().and_then(|t| self.icons.borrow_mut().get(t, dev));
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
                    div().id("preview-loading").role(Role::Status).aria_label("Loading preview").text_sm().text_color(muted).child("Loading preview…").into_any_element()
                }
            }
            PreviewContent::Folder { stats, measuring } => {
                let modified = entry.modified_text();
                let mut summary = match stats {
                    Some(stats) => format!("{} · {} files · {} folders", fs::format_size(stats.bytes), stats.files, stats.dirs),
                    None if *measuring => "Calculating folder size…".into(),
                    None => "Folder size unavailable".into(),
                };
                if stats.is_some_and(|stats| stats.skipped > 0) {
                    summary.push_str(" (partial, some items were skipped)");
                }
                h_flex()
                    .items_center()
                    .gap_4()
                    .child(self.native(Some(icons::icon_source(entry)), 64., fs::icon_for(entry), muted))
                    .child(v_flex().min_w_0().gap_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).truncate().child(entry.name.clone()))
                        .child(div().id("preview-folder-summary").role(Role::Label).aria_value(SharedString::from(summary.clone())).text_sm().child(summary))
                        .when(!modified.is_empty(), |d| d.child(div().text_sm().text_color(muted).child(format!("Modified {modified}")))))
                    .into_any_element()
            }
            PreviewContent::Text { text, truncated } => v_flex()
                .id("preview-text")
                .size_full()
                .overflow_y_scroll()
                .when_some(scroll, |d, handle| d.track_scroll(handle))
                .gap_2()
                .child(div().id("preview-text-content").role(Role::Label).aria_value(text.clone()).font_family("Consolas").text_sm().text_color(fg).whitespace_normal().child(text.clone()))
                .when(*truncated, |d| d.child(div().text_xs().text_color(muted).child("Preview shows the beginning of the file only.")))
                .into_any_element(),
        }
    }

    fn render_peek_media(&self, index: usize, kind: media::Kind, show_controls: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (accent, muted, bg) = (theme.primary, theme.muted_foreground, theme.background);
        let [_, _, _, _, play, repeat, mute, volume] = &self.peek_controls;
        let [_, _, _, _, can_play, ready, _, _] = self.peek_controls_enabled(index);
        let state = &self.peek_media_status;
        let play_label = if state.playing { "Pause" } else if !can_play { "Loading…" } else { "Play" };
        let play_icon = if state.playing { "icons/pause.svg" } else { "icons/play.svg" };
        let mute_label = if state.muted { "Unmute" } else { "Mute" };
        let mute_icon = if state.muted { "icons/volume-x.svg" } else { "icons/volume-2.svg" };
        let repeat_label = if state.repeating { "Turn repeat off" } else { "Turn repeat on" };
        let progress = if state.duration > 0.0 { (state.position / state.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
        let stamp = |seconds: f64| {
            let seconds = seconds.max(0.0) as u64;
            format!("{}:{:02}", seconds / 60, seconds % 60)
        };
        let time = format!("{} / {}", stamp(state.position), stamp(state.duration));
        let video = self.peek_playback.as_ref().filter(|_| self.peek_uses_video_surface(kind));
        let picture = if let Some(video) = video {
            let surface = video.surface.clone();
            let shown = self.peek_is_shown();
            div().id("peek-video").role(Role::Image).aria_label("Video playback").size_full()
                .when(shown, |d| d.child(canvas(move |bounds, window, _| surface.layout(bounds, window), |_, _, _, _| {}).size_full()))
                .into_any_element()
        } else if kind == media::Kind::Audio || state.has_video == Some(false) {
            div().size_full().bg(bg).flex().items_center().justify_center().text_color(accent)
                .child(icon("icons/music.svg").large()).into_any_element()
        } else {
            div().size_full().bg(bg).p_3().child(self.render_preview_body(None, cx)).into_any_element()
        };
        if !show_controls && state.error.is_none() {
            return picture;
        }
        let duration = state.duration;
        let timeline = self.peek_media_track(progress, ready && duration > 0., cx, move |this, fraction| {
            this.seek_peek(f64::from(fraction) * duration);
        });
        let volume_label = format!("{}%", state.volume);
        let volume_track = self.peek_media_track(f32::from(state.volume) / 100., ready, cx, |this, fraction| {
            this.set_peek_volume((fraction * 100.).round() as u8);
        });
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

    fn peek_media_track(
        &self, progress: f32, enabled: bool, cx: &mut Context<Self>,
        on_seek: impl Fn(&Self, f32) + 'static,
    ) -> Div {
        let bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::default()));
        let track_bounds = bounds.clone();
        div().relative().flex_1().min_w_0().h(px(18.)).flex().items_center()
            .child(div().w_full().h(px(3.)).rounded_full().bg(rgb(0x59616b))
                .child(div().h_full().w(relative(progress)).rounded_full().bg(rgb(0xe7eef7))))
            .child(canvas(move |rect, _, _| track_bounds.set(rect), |_, _, _, _| {}).absolute().inset_0())
            .when(enabled, |d| d.cursor_pointer().on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, _| {
                let rect = bounds.get();
                let width = f32::from(rect.size.width);
                if width > 0. {
                    let fraction = (f32::from(event.position.x - rect.left()) / width).clamp(0., 1.);
                    on_seek(this, fraction);
                }
            })))
    }

    fn peek_uses_video_surface(&self, kind: media::Kind) -> bool {
        kind == media::Kind::Video && self.peek_playback.is_some()
            && self.peek_media_status.has_video != Some(false) && self.peek_media_status.error.is_none()
    }

    fn peek_size(&self, viewport: Size<Pixels>, dpi: f32) -> Size<Pixels> {
        let content = self.preview.as_ref().map(|preview| &preview.content);
        match content {
            Some(PreviewContent::Image { dimensions: (width, height), .. }) => {
                fit_peek_visual(viewport, *width as f32 / dpi, *height as f32 / dpi, false)
            }
            Some(PreviewContent::Media(media::Kind::Video)) if self.peek_media_status.has_video != Some(false) => {
                let (width, height) = self.peek_media_status.video_size.map_or((800., 450.), |(w, h)| (w as f32 / dpi, h as f32 / dpi));
                fit_peek_visual(viewport, width, height, true)
            }
            Some(PreviewContent::Media(_) | PreviewContent::Folder { .. }) => size(px(560.), px(290.)).min(&viewport),
            _ => size(px(920.), px(680.)).min(&viewport),
        }
    }

    fn render_peek(&self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (popover, border, bg) = (theme.popover, theme.border, theme.background);
        let name = self.tab().entries[index].name.clone();
        let has_previous = self.peek_neighbor(index, false).is_some();
        let has_next = self.peek_neighbor(index, true).is_some();
        let [previous, next, open, close, ..] = &self.peek_controls;
        let keyboard = window.last_input_was_keyboard();
        let show_header = self.peek_header_hovered || (keyboard
            && self.peek_controls[..4].iter().any(|control| control.is_focused(window)));
        let show_transport = self.peek_transport_hovered || self.peek_transport_until.is_some() || (keyboard
            && self.peek_controls[4..].iter().any(|control| control.is_focused(window)));
        let bounds = self.peek_bounds.clone();
        let content = self.preview.as_ref().map(|preview| &preview.content);
        let body = match content {
            Some(PreviewContent::Media(kind)) => self.render_peek_media(index, *kind, show_transport, cx),
            _ => self.render_preview_body(Some(&self.peek_scroll), cx),
        };
        let image = matches!(content, Some(PreviewContent::Image { .. }));
        let media = matches!(content, Some(PreviewContent::Media(_)));
        let video = matches!(content, Some(PreviewContent::Media(kind)) if self.peek_uses_video_surface(*kind));
        let mut body = Some(div().flex_1().min_h_0().overflow_hidden().when(!media, |d| d.bg(bg))
            .when(image || video, |d| d.absolute().inset_0())
            .when(!image && !media, |d| d.p_3())
            .child(body));
        let visual_body = if image || video { body.take() } else { None };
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
            // Video sits in its own window beneath Peek; a border here would draw a dark line over it.
            .when(!video, |d| d.border_1().border_color(border.opacity(0.45)))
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
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(div().id("peek-title").text_sm().font_weight(FontWeight::SEMIBOLD).role(Role::Heading).aria_label(SharedString::from(name.clone())).truncate().tooltip(tip(name.clone())).child(name)),
                    )
                    .child(self.button("peek-previous", Some("icons/chevron-up.svg"), None, "Previous item (Up)", has_previous, cx, |this, _, w, cx| this.step_peek(false, w, cx)).track_focus(previous))
                    .child(self.button("peek-next", Some("icons/chevron-down.svg"), None, "Next item (Down)", has_next, cx, |this, _, w, cx| this.step_peek(true, w, cx)).track_focus(next))
                    .child(self.button("peek-open", None, Some("Open"), "Open item", true, cx, |this, _, w, cx| this.open_peek_item(w, cx)).track_focus(open))
                    .child(self.button("peek-close", Some("icons/x.svg"), None, "Close Peek (Esc)", true, cx, |this, _, w, cx| this.close_peek(w, cx)).track_focus(close)),
            ))
            .children(body)
            .into_any_element()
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
            }
            [] => {
                let t = self.tab();
                header = div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t.location.title()).into_any_element();
                rows.push(("Items".into(), t.entries.len().to_string()));
                if let Some(d) = t.location.dir() {
                    rows.push(("Path".into(), d.display().to_string()));
                }
            }
            _ => {
                header = div().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!("{} items selected", sel.len())).into_any_element();
                if let Some(s) = self.selection_summary() {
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

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.menu.as_ref()?;
        let theme = cx.theme();
        let (popover, border, hover, muted, danger) = (theme.popover, theme.border, theme.list_active, theme.muted_foreground, theme.danger);
        let items = menu.items.iter().enumerate().map(|(i, it)| match it {
            MenuItem::Separator => div().h(px(1.)).my_1().mx_2().bg(border).into_any_element(),
            MenuItem::Action { label, shortcut, enabled, checked, danger: is_danger, .. } => {
                let enabled = *enabled;
                h_flex()
                    .id(("menu-item", i))
                    .role(Role::MenuItem)
                    .aria_label(SharedString::from(label.clone()))
                    .when_some(*checked, |d, c| d.aria_selected(c))
                    .h(px(28.))
                    .mx_1()
                    .px_2()
                    .gap_2()
                    .rounded_sm()
                    .text_sm()
                    .when(menu.highlighted == Some(i), |d| d.bg(hover))
                    .when(!enabled, |d| d.opacity(0.4))
                    .when(*is_danger, |d| d.text_color(danger))
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if let Some(m) = &mut this.menu {
                            if m.highlighted != Some(i) && enabled {
                                m.highlighted = Some(i);
                                cx.notify();
                            }
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| this.menu_activate(i, window, cx)))
                    .child(div().w(px(16.)).flex_shrink_0().when(checked == &Some(true), |d| d.child(icon("icons/check.svg").xsmall())))
                    .child(div().flex_1().whitespace_nowrap().child(label.clone()))
                    .when_some(*shortcut, |d, k| d.child(div().pl_4().text_xs().text_color(muted).child(k)))
                    .into_any_element()
            }
        });
        Some(
            deferred(
                anchored().position(menu.position).snap_to_window_with_margin(px(8.)).child(
                    v_flex()
                        .id("menu")
                        .key_context("Menu")
                        .track_focus(&self.menu_focus)
                        .role(Role::Menu)
                        .aria_label(SharedString::from(menu.label.clone()))
                        .min_w(px(230.))
                        .py_1()
                        .bg(popover)
                        .border_1()
                        .border_color(border)
                        .rounded_md()
                        .shadow_lg()
                        .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_menu(window, cx)))
                        .children(items),
                ),
            )
            .with_priority(5),
        )
    }

    fn dialog_button(
        &self,
        id: &'static str,
        label: &str,
        primary: bool,
        danger: bool,
        focus: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (bg, fg) = if danger {
            (theme.danger, theme.danger_foreground)
        } else if primary {
            (theme.primary, theme.primary_foreground)
        } else {
            (theme.secondary, theme.foreground)
        };
        let ring = theme.ring;
        let el = div()
            .id(id)
            .role(Role::Button)
            .aria_label(SharedString::from(label.to_string()))
            .tab_stop(true)
            .px_4()
            .h(px(32.))
            .flex()
            .items_center()
            .rounded_md()
            .text_sm()
            .cursor_pointer()
            .bg(bg)
            .text_color(fg)
            .border_2()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(ring))
            .hover(|d| d.opacity(0.9))
            .on_click(cx.listener(on_click))
            .child(label.to_string());
        if focus { el.track_focus(&self.dialog_focus) } else { el.focusable() }
    }

    fn render_modal(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let modal = self.modal.as_ref()?;
        let theme = cx.theme();
        let (popover, border, muted, overlay, danger, success) =
            (theme.popover, theme.border, theme.muted_foreground, theme.overlay, theme.danger, theme.success);
        let _ = window;

        let (title, body, buttons): (String, AnyElement, AnyElement) = match modal {
            Modal::Confirm { title, message, confirm, danger: is_danger, .. } => (
                title.clone(),
                div().text_sm().whitespace_normal().child(message.clone()).into_any_element(),
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(self.dialog_button("dlg-confirm", confirm, true, *is_danger, false, cx, |this, _, w, cx| this.confirm_modal(w, cx)))
                    .child(self.dialog_button("dlg-cancel", "Cancel", false, false, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                    .into_any_element(),
            ),
            Modal::Conflict { conflict, apply_all, .. } => {
                let name = conflict.target.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let dest = conflict.target.parent().map(|p| p.display().to_string()).unwrap_or_default();
                let describe = |p: &Path, is_dir: bool| -> String {
                    let md = std::fs::metadata(p).ok();
                    let size = if is_dir { "Folder".to_string() } else { md.as_ref().map(|m| fs::format_size(m.len())).unwrap_or_default() };
                    let date = md.and_then(|m| m.modified().ok()).map(fs::format_time).unwrap_or_default();
                    format!("{size} · modified {date}")
                };
                let src = describe(&conflict.source, conflict.source_is_dir);
                let dst = describe(&conflict.target, conflict.target_is_dir);
                let all = *apply_all;
                (
                    "Replace or skip?".into(),
                    v_flex()
                        .gap_2()
                        .text_sm()
                        .child(format!("The destination already has an item named “{name}”."))
                        .child(div().text_xs().text_color(muted).child(dest))
                        .child(v_flex().gap_1().p_2().rounded_md().border_1().border_color(border).child(div().font_weight(FontWeight::SEMIBOLD).child("Incoming")).child(div().text_xs().child(src)))
                        .child(v_flex().gap_1().p_2().rounded_md().border_1().border_color(border).child(div().font_weight(FontWeight::SEMIBOLD).child("Already there")).child(div().text_xs().child(dst)))
                        .when(conflict.source_is_dir && conflict.target_is_dir, |d| {
                            d.child(div().text_xs().text_color(muted).child("Replace merges the folders; files with the same names inside are overwritten."))
                        })
                        .when(conflict.more_items, |d| {
                            d.child(
                                h_flex()
                                    .id("apply-all")
                                    .role(Role::CheckBox)
                                    .aria_toggled(if all { Toggled::True } else { Toggled::False })
                                    .aria_label("Do this for all remaining conflicts")
                                    .tab_stop(true)
                                    .focusable()
                                    .gap_2()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(Modal::Conflict { apply_all, .. }) = &mut this.modal {
                                            *apply_all = !*apply_all;
                                            cx.notify();
                                        }
                                    }))
                                    .child(icon(if all { "icons/square-check.svg" } else { "icons/square.svg" }).small())
                                    .child("Do this for all remaining conflicts"),
                            )
                        })
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(self.dialog_button("dlg-replace", "Replace", false, true, false, cx, |this, _, w, cx| this.answer_conflict(Resolution::Replace, w, cx)))
                        .child(self.dialog_button("dlg-keep", "Keep both", true, false, true, cx, |this, _, w, cx| this.answer_conflict(Resolution::KeepBoth, w, cx)))
                        .child(self.dialog_button("dlg-skip", "Skip", false, false, false, cx, |this, _, w, cx| this.answer_conflict(Resolution::Skip, w, cx)))
                        .child(self.dialog_button("dlg-stop", "Cancel operation", false, false, false, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::Properties(info) => {
                let mut rows = info.rows.clone();
                if info.needs_stats {
                    rows.push((
                        "Size".into(),
                        match info.stats {
                            Some(s) => {
                                let qualifier = if s.skipped > 0 { " (partial, some items were skipped)" } else { "" };
                                format!("{} ({} bytes) · {} files, {} folders{qualifier}", fs::format_size(s.bytes), s.bytes, s.files, s.dirs)
                            }
                            None => "Calculating…".into(),
                        },
                    ));
                }
                let single = (info.paths.len() == 1).then(|| info.paths[0].clone());
                let paths = info.paths.clone();
                (
                    info.title.clone(),
                    v_flex()
                        .gap_1p5()
                        .text_sm()
                        .child(h_flex().gap_2().pb_2().child(icon(info.icon).text_color(muted)).child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(info.title.clone())))
                        .children(rows.into_iter().enumerate().map(|(i, (k, v))| {
                            h_flex()
                                .id(("prop", i))
                                .role(Role::Row)
                                .aria_label(SharedString::from(format!("{k}: {v}")))
                                .items_start()
                                .gap_3()
                                .child(div().w(px(110.)).flex_shrink_0().text_color(muted).child(k))
                                .child(div().flex_1().min_w_0().whitespace_normal().child(v))
                        }))
                        .into_any_element(),
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(self.dialog_button("dlg-copypath", "Copy path", false, false, false, cx, move |this, _, _, cx| {
                            let text = paths.iter().map(|p| format!("\"{}\"", p.display())).collect::<Vec<_>>().join("\r\n");
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            this.announce("Copied path");
                            cx.notify();
                        }))
                        .when_some(single, |d, p| {
                            d.child(self.dialog_button("dlg-winprops", "Windows Properties…", false, false, false, cx, move |this, _, _, _| {
                                this.windows_properties(p.clone())
                            }))
                        })
                        .child(self.dialog_button("dlg-close", "Close", true, false, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                        .into_any_element(),
                )
            }
            Modal::History => (
                "Operation history".into(),
                if self.history.is_empty() {
                    div().text_sm().text_color(muted).child("No operations yet in this window.").into_any_element()
                } else {
                    v_flex()
                        .id("history")
                        .role(Role::List)
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .gap_1()
                        .children(self.history.iter().enumerate().map(|(i, rec)| {
                            let problems = rec.results.iter().any(|r| r.outcome.is_problem()) || !rec.details.is_empty();
                            let retry = !rec.retryable().is_empty();
                            h_flex()
                                .id(("hist", i))
                                .role(Role::ListItem)
                                .aria_label(SharedString::from(format!("{} at {}", rec.title, rec.when)))
                                .p_1p5()
                                .gap_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(border)
                                .text_sm()
                                .child(icon(if problems { "icons/triangle-alert.svg" } else { "icons/circle-check.svg" }).small().text_color(if problems { danger } else { success }))
                                .child(v_flex().flex_1().min_w_0().child(div().whitespace_normal().child(rec.title.clone())).child(div().text_xs().text_color(muted).child(rec.when.clone())))
                                .child(self.button(("hist-details", i), Some("icons/list.svg"), None, "Details", true, cx, move |this, _, w, cx| this.show_history_details(i, w, cx)))
                                .when(retry, |d| {
                                    d.child(self.button(("hist-retry", i), Some("icons/rotate-ccw.svg"), Some("Retry"), "Retry the items that didn't finish", true, cx, move |this, _, w, cx| this.retry(i, w, cx)))
                                })
                        }))
                        .into_any_element()
                },
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(self.dialog_button("dlg-close", "Close", true, false, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                    .into_any_element(),
            ),
            Modal::Results { title, results } => (
                "What happened".into(),
                v_flex()
                    .gap_2()
                    .text_sm()
                    .child(title.clone())
                    .child(
                        v_flex()
                            .id("results")
                            .role(Role::List)
                            .max_h(px(300.))
                            .overflow_y_scroll()
                            .gap_1()
                            .children(results.iter().enumerate().map(|(i, r)| {
                                let (label, color, msg) = match &r.outcome {
                                    Outcome::Done => ("Done", success, String::new()),
                                    Outcome::Partial(m) => ("Partly done", danger, m.clone()),
                                    Outcome::Skipped(m) => ("Skipped", muted, m.clone()),
                                    Outcome::Failed(m) => ("Failed", danger, m.clone()),
                                    Outcome::Cancelled => ("Cancelled", muted, String::new()),
                                };
                                let name = r.source.display().to_string();
                                v_flex()
                                    .id(("result", i))
                                    .role(Role::ListItem)
                                    .aria_label(SharedString::from(format!("{label}: {name}. {msg}")))
                                    .p_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(border)
                                    .child(h_flex().gap_2().child(div().w(px(70.)).flex_shrink_0().text_color(color).child(label)).child(div().flex_1().min_w_0().truncate().child(name)))
                                    .when(!msg.is_empty(), |d| d.child(div().pl(px(78.)).text_xs().text_color(muted).whitespace_normal().child(msg)))
                            })),
                    )
                    .into_any_element(),
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(self.dialog_button("dlg-close", "Close", true, false, true, cx, |this, _, w, cx| this.close_modal(w, cx)))
                    .into_any_element(),
            ),
        };

        let alert = matches!(modal, Modal::Confirm { .. } | Modal::Conflict { .. });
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
                    .bg(overlay)
                    .bg(black().opacity(0.45))
                    .occlude()
                    .child(
                        v_flex()
                            .id("dialog")
                            .key_context("Dialog")
                            .role(if alert { Role::AlertDialog } else { Role::Dialog })
                            .aria_label(SharedString::from(title.clone()))
                            .w(px(480.))
                            .max_w(relative(0.9))
                            .p_5()
                            .gap_4()
                            .bg(popover)
                            .border_1()
                            .border_color(border)
                            .rounded_lg()
                            .shadow_lg()
                            .child(div().id("dialog-title").text_lg().font_weight(FontWeight::SEMIBOLD).role(Role::Heading).child(title))
                            .child(body)
                            .child(buttons),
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
        Self { explorer: explorer.downgrade(), owner, device_size: None, _observer: observer, _release: release }
    }

    fn geometry(&self, window: &Window, cx: &App) -> (Size<Pixels>, f32) {
        win::peek_display_geometry(self.owner).unwrap_or_else(|| {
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
            this.peek_index()?;
            this.sync_preview(window, cx);
            this.start_peek_media(window);
            this.sync_peek_media_status();
            Some(this.peek_size(viewport, scale))
        })?;
        let device_size = Self::device_size(size, scale);
        self.device_size = Some(device_size);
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
        let preview = explorer.update(cx, |this, cx| {
            let index = this.peek_index()?;
            this.sync_preview(window, cx);
            this.start_peek_media(window);
            let size = Self::device_size(this.peek_size(viewport, scale), scale);
            let name = this.tab().entries[index].name.clone();
            let shown_session = this.shown_peek_session();
            Some((size, name, shown_session, this.render_peek(index, window, cx)))
        });
        let Some((size, name, shown_session, contents)) = preview else {
            // Hidden between uses; kept for the next Peek.
            return div().into_any_element();
        };
        window.set_rem_size(cx.theme().font_size);
        window.set_window_title(&format!("{name} — Peek"));
        if let Some(session) = shown_session.filter(|_| self.device_size != Some(size)) {
            self.device_size = Some(size);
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
                win::center_peek_hwnd(hwnd, owner, width, height);
            }).detach();
        }
        contents
    }
}

impl Render for Explorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, fg, primary, danger, popover) = (theme.background, theme.foreground, theme.primary, theme.danger, theme.popover);
        window.set_window_title(&format!("{} — Ferrule", self.tab().location.title()));
        self.scale.set(window.scale_factor());
        self.sync_preview(window, cx);

        if self.focus_dialog && self.modal.is_some() {
            self.focus_dialog = false;
            cx.defer_in(window, |this, window, cx| window.focus(&this.dialog_focus, cx));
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
            .on_action(cx.listener(Self::new_window))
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
            .on_action(cx.listener(Self::focus_next_pane))
            .on_action(cx.listener(Self::focus_prev_pane))
            .on_action(cx.listener(Self::toggle_preview))
            .on_action(cx.listener(Self::toggle_details_pane))
            .on_action(cx.listener(Self::view_larger))
            .on_action(cx.listener(Self::view_smaller))
            .on_action(cx.listener(Self::view_details))
            .on_action(cx.listener(Self::view_list))
            .on_action(cx.listener(Self::view_small))
            .on_action(cx.listener(Self::view_medium))
            .on_action(cx.listener(Self::view_large))
            // Mouse side buttons.
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Back), cx.listener(|this, _, window, cx| this.go_back(&Back, window, cx)))
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Forward), cx.listener(|this, _, window, cx| this.go_forward(&Forward, window, cx)))
            // Column / sidebar resizing.
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.resizing.is_some() {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        this.drag_resize(ev.position.x, cx);
                    } else {
                        this.end_resize(cx);
                    }
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_resize(cx)))
            // Drag: commit the drop hint and hand off to the shell when leaving the window.
            .on_drag_move::<DraggedItems>(cx.listener(|this, ev: &DragMoveEvent<DraggedItems>, window, cx| {
                this.commit_drop_hint(cx);
                let p = ev.event.position;
                let size = window.viewport_size();
                if std::env::var_os("FERRULE_DEBUG").is_some() {
                    eprintln!("drag move {p:?} viewport {size:?}");
                }
                if p.x < px(0.) || p.y < px(0.) || p.x > size.width || p.y > size.height {
                    let paths = ev.drag(cx).paths.clone();
                    this.drag_out(paths, window, cx);
                }
            }))
            .on_drag_move::<ExternalPaths>(cx.listener(|this, _: &DragMoveEvent<ExternalPaths>, _, cx| this.commit_drop_hint(cx)));

        let is_settings = self.tab().location == Location::Settings;
        let header = (!is_settings && self.tab().mode == ViewMode::Details).then(|| self.render_header(cx).into_any_element());
        let side = if is_settings { None } else { self.render_side_pane(cx) };
        let main = if is_settings {
            self.render_settings(cx).into_any_element()
        } else {
            self.render_list(window, cx).into_any_element()
        };
        root.child(TitleBar::new().pl(px(8.)).child(self.render_tabs(cx)))
            .when(!is_settings || self.editing_path, |d| d.child(self.render_toolbar(cx)))
            .when(!is_settings, |d| d.child(self.render_command_bar(cx)).child(self.render_banners(cx)))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(window, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .children(header)
                            .child(main)
                            .child(self.render_ops(cx))
                            .when(!is_settings, |d| d.child(self.render_status(cx))),
                    )
                    .children(side),
            )
            .when_some(hint, |d, h| {
                d.child(
                    deferred(
                        div()
                            .absolute()
                            .left(h.position.x + px(20.))
                            .top(h.position.y + px(30.))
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
            .children(self.render_menu(cx))
            .children(self.render_modal(window, cx))
    }
}
