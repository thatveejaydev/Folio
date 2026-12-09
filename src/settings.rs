//! The Settings page (a tab in the Explorer window): Windows 11 Settings-style cards grouped
//! into sections, with a "Find a setting" filter. State and actions live in `explorer.rs`.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::explorer::{Explorer, FolderSetting, ToggleCommandBar, ToggleDetailsPane, TogglePreview, ToggleHidden, ToggleProtected, hotkey_is_custom};
use crate::fs::{self, DriveKind};
use crate::prefs::{NewTabTarget, Prefs, Startup, ThemePref};

fn icon(path: &'static str) -> Icon {
    Icon::new(IconName::File).path(path)
}

/// Colours of the page, after Windows 11 Settings on top of Explorer's palette.
#[derive(Clone, Copy)]
struct Palette {
    page: Hsla,
    card: Hsla,
    sub: Hsla,
    border: Hsla,
    fg: Hsla,
    muted: Hsla,
    accent: Hsla,
    on_accent: Hsla,
    control: Hsla,
    control_hover: Hsla,
    control_border: Hsla,
    ring: Hsla,
    info: (Hsla, Hsla, Hsla),
    warn: (Hsla, Hsla, Hsla),
}

impl Palette {
    fn new(cx: &App) -> Self {
        let t = cx.theme();
        let c = |hex: u32| -> Hsla { rgb(hex).into() };
        if t.mode.is_dark() {
            Palette {
                page: t.background,
                card: c(0x232323),
                sub: c(0x1f1f1f),
                border: c(0x2e2e2e),
                fg: t.foreground,
                muted: t.muted_foreground,
                accent: crate::view::accent_color(cx),
                on_accent: c(0x000000),
                control: c(0x2d2d2d),
                control_hover: c(0x353535),
                control_border: c(0x3d3d3d),
                ring: c(0xffffff),
                info: (c(0x242b33), c(0x314152), c(0x4cc2ff)),
                warn: (c(0x3b3019), c(0x594620), c(0xfce100)),
            }
        } else {
            Palette {
                page: c(0xf3f3f3),
                card: c(0xffffff),
                sub: c(0xfafafa),
                border: c(0xe5e5e5),
                fg: t.foreground,
                muted: t.muted_foreground,
                accent: crate::view::accent_color(cx),
                on_accent: c(0xffffff),
                control: c(0xffffff),
                control_hover: c(0xf6f6f6),
                control_border: c(0xd6d6d6),
                ring: c(0x000000),
                info: (c(0xf4f8fc), c(0xd6e4f0), c(0x0067c0)),
                warn: (c(0xfff4ce), c(0xf0dca0), c(0x9d5d00)),
            }
        }
    }
}

/// One row of a card: icon, title and description, and its control on the right.
struct Row {
    icon: Option<&'static str>,
    title: SharedString,
    desc: Option<SharedString>,
    control: Option<AnyElement>,
    enabled: bool,
}

fn row(icon: &'static str, title: impl Into<SharedString>, desc: impl Into<SharedString>) -> Row {
    Row { icon: Some(icon), title: title.into(), desc: Some(desc.into()), control: None, enabled: true }
}

/// A nested row under a parent setting (indented, no icon).
fn sub_row(title: impl Into<SharedString>, desc: impl Into<SharedString>) -> Row {
    Row { icon: None, title: title.into(), desc: Some(desc.into()), control: None, enabled: true }
}

impl Row {
    fn control(mut self, e: impl IntoElement) -> Self {
        self.control = Some(e.into_any_element());
        self
    }

    fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    fn render(self, c: Palette, nested: bool) -> Div {
        h_flex()
            .min_h(px(if nested { 56. } else { 68. }))
            .px_4()
            .py_3()
            .gap_4()
            .when(nested, |d| d.pl(px(56.)).bg(c.sub))
            .when_some(self.icon, |d, p| d.child(icon(p).text_color(c.fg).flex_shrink_0()))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .when(!self.enabled, |d| d.opacity(0.45))
                    .child(div().text_sm().child(self.title))
                    .when_some(self.desc, |d, t| d.child(div().text_xs().text_color(c.muted).child(t))),
            )
            .when_some(self.control, |d, e| d.child(div().flex_shrink_0().when(!self.enabled, |d| d.opacity(0.45)).child(e)))
    }
}

/// A card made of rows (the first is the parent; the rest are nested under it).
fn card(c: Palette, first: Row, nested: Vec<AnyElement>) -> AnyElement {
    v_flex()
        .bg(c.card)
        .border_1()
        .border_color(c.border)
        .rounded(px(4.))
        .overflow_hidden()
        .child(first.render(c, false))
        .children(nested.into_iter().map(|e| div().border_t_1().border_color(c.border).child(e)))
        .into_any_element()
}

/// An informational or warning bar.
fn info_bar(c: Palette, warn: bool, text: impl Into<SharedString>, action: Option<AnyElement>) -> Div {
    let (bg, border, fg) = if warn { c.warn } else { c.info };
    h_flex()
        .px_4()
        .py_2p5()
        .gap_3()
        .bg(bg)
        .border_1()
        .border_color(border)
        .rounded(px(4.))
        .child(icon(if warn { "icons/triangle-alert.svg" } else { "icons/info.svg" }).small().text_color(fg).flex_shrink_0())
        .child(div().flex_1().min_w_0().text_sm().child(text.into()))
        .children(action)
}

/// A section: heading and its cards, or nothing when the filter hides every card.
struct Section {
    id: &'static str,
    title: &'static str,
    cards: Vec<AnyElement>,
}

/// An indented row under an expanded setting.
fn indented(c: Palette) -> Div {
    h_flex().pl(px(56.)).pr_4().py_2p5().gap_3().bg(c.sub).border_t_1().border_color(c.border).text_sm()
}

/// A searchable set of removable pills (excluded folder names / file types).
struct PillList<'a> {
    /// Element ID prefix.
    id: &'static str,
    filter: &'a Entity<InputState>,
    /// (label, value passed to `remove`) of the items matching the search.
    shown: Vec<(String, String)>,
    total: usize,
    query: &'a str,
    /// Shown when there is nothing at all.
    none: &'static str,
    /// "types", "names": for "No excluded types match …".
    noun: &'static str,
    remove: fn(&mut Explorer, String, &mut Context<Explorer>),
}

impl Explorer {
    /// The search row and the pills of a [`PillList`] (or the "none" line).
    fn pill_list(&self, list: PillList, locked: bool, c: Palette, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if list.total == 0 {
            return vec![indented(c).text_color(c.muted).child(list.none).into_any_element()];
        }
        let count = if list.query.trim().is_empty() { String::new() } else { format!("{} of {}", list.shown.len(), list.total) };
        let search = Input::new(list.filter).h(px(32.)).prefix(icon("icons/search.svg").small().text_color(c.muted));
        let search_row = indented(c)
            .child(div().flex_1().min_w_0().key_context("PillSearch").child(self.fluent_input(search, list.filter, window, cx)))
            .child(div().flex_shrink_0().text_color(c.muted).child(count));
        let mut pills = h_flex().flex_wrap().gap_2();
        if list.shown.is_empty() {
            pills = pills.child(div().text_color(c.muted).child(format!("No excluded {} match \"{}\".", list.noun, list.query.trim())));
        }
        let remove = list.remove;
        for (i, (label, value)) in list.shown.into_iter().enumerate() {
            pills = pills.child(
                self.control_style((list.id, i), c, !locked)
                    .h(px(26.))
                    .px_2p5()
                    .gap_1p5()
                    .rounded_full()
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Remove {label}")))
                    .child(label)
                    .child(icon("icons/x.svg").xsmall().text_color(c.muted))
                    .when(!locked, |d| d.on_click(cx.listener(move |this, _, _, cx| remove(this, value.clone(), cx)))),
            );
        }
        vec![search_row.into_any_element(), indented(c).items_start().child(pills).into_any_element()]
    }

    fn control_style(&self, id: impl Into<ElementId>, c: Palette, enabled: bool) -> Stateful<Div> {
        h_flex()
            .id(id.into())
            .focusable()
            .tab_stop(enabled)
            .h(px(32.))
            .px_3()
            .gap_2()
            .rounded(px(4.))
            .text_sm()
            .bg(c.control)
            .border_1()
            .border_color(c.control_border)
            .focus_visible(move |s| s.border_color(c.ring))
            .when(enabled, |d| d.cursor_pointer().hover(move |d| d.bg(c.control_hover)))
    }

    /// A standard push button.
    fn settings_button(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        c: Palette,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        self.control_style(id, c, enabled)
            .role(Role::Button)
            .aria_label(label)
            .flex_shrink_0()
            .child(label)
            .when(enabled, |d| d.on_click(cx.listener(move |this, _, w, cx| on(this, w, cx))))
    }

    /// An On/Off toggle switch.
    fn switch(
        &self,
        id: impl Into<ElementId>,
        label: &str,
        on: bool,
        enabled: bool,
        c: Palette,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Self, bool, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let track = div()
            .w(px(40.))
            .h(px(20.))
            .flex()
            .items_center()
            .px(px(3.))
            .rounded_full()
            .border_1()
            .when(on, |d| d.justify_end().bg(c.accent).border_color(c.accent))
            .when(!on, |d| d.justify_start().border_color(c.muted))
            .child(div().size(px(12.)).rounded_full().bg(if on { c.on_accent } else { c.muted }));
        h_flex()
            .id(id.into())
            .focusable()
            .tab_stop(enabled)
            .role(Role::Switch)
            .aria_label(SharedString::from(label.to_string()))
            .aria_toggled(if on { Toggled::True } else { Toggled::False })
            .gap_3()
            .px_1()
            .py_0p5()
            .rounded(px(4.))
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(c.ring))
            .text_sm()
            .child(div().w(px(24.)).text_right().child(if on { "On" } else { "Off" }))
            .child(track)
            .when(enabled, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, w, cx| set(this, !on, w, cx))))
    }

    /// A drop-down showing `value`; its choices open as a menu under it.
    fn combo(&self, key: &'static str, label: &str, value: String, enabled: bool, c: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let anchors = self.settings_anchors.clone();
        self.control_style(key, c, enabled)
            .role(Role::ComboBox)
            .aria_label(SharedString::from(format!("{label}: {value}")))
            .relative()
            .w(px(240.))
            .justify_between()
            .child(div().min_w_0().truncate().child(value))
            .child(icon("icons/chevron-down.svg").xsmall().text_color(c.muted))
            .child(
                canvas(move |bounds, _, _| {
                    anchors.borrow_mut().insert(key, bounds);
                }, |_, _, _, _| {})
                .absolute()
                .inset_0(),
            )
            .when(enabled, |d| d.on_click(cx.listener(move |this, _, w, cx| this.open_settings_combo(key, w, cx))))
    }

    /// A 0–100 volume slider (click or Left/Right/Home/End).
    fn volume_slider(&self, volume: u8, c: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let anchors = self.settings_anchors.clone();
        let fraction = f32::from(volume.min(100)) / 100.;
        let track = div()
            .id("peek-volume")
            .focusable()
            .tab_stop(true)
            .role(Role::Slider)
            .aria_label(SharedString::from(format!("Peek volume, {volume}%")))
            .relative()
            .w(px(160.))
            .h(px(24.))
            .flex()
            .items_center()
            .cursor_pointer()
            .rounded(px(4.))
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(c.ring))
            .child(
                div()
                    .mx(px(7.))
                    .flex_1()
                    .h(px(4.))
                    .rounded_full()
                    .bg(c.control_border)
                    .child(div().h_full().w(relative(fraction)).rounded_full().bg(c.accent)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(4.))
                    .left(px(146. * fraction))
                    .size(px(14.))
                    .rounded_full()
                    .bg(c.accent)
                    .border_2()
                    .border_color(c.card),
            )
            .child(
                canvas(move |bounds, _, _| {
                    anchors.borrow_mut().insert("peek-volume", bounds);
                }, |_, _, _, _| {})
                .absolute()
                .inset_0(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    let Some(b) = this.settings_anchors.borrow().get("peek-volume").copied() else { return };
                    let inner = (f32::from(b.size.width) - 14.).max(1.);
                    let f = ((f32::from(ev.position.x - b.origin.x) - 7.) / inner).clamp(0., 1.);
                    this.set_peek_volume((f * 100.).round() as u8, true, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                let v = i16::from(this.peek_volume);
                let next = match ev.keystroke.key.as_str() {
                    "left" | "down" => v - 5,
                    "right" | "up" => v + 5,
                    "home" => 0,
                    "end" => 100,
                    _ => return,
                };
                cx.stop_propagation();
                this.set_peek_volume(next.clamp(0, 100) as u8, true, cx);
                cx.notify();
            }));
        h_flex().gap_3().child(div().w(px(36.)).text_sm().text_right().child(format!("{volume}%"))).child(track)
    }

    /// The chosen folder of a "A specific folder…" setting, with Browse….
    fn folder_row(&self, id: &'static str, path: &PathBuf, which: FolderSetting, c: Palette, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .pl(px(56.))
            .pr_4()
            .py_3()
            .gap_2()
            .bg(c.sub)
            .child(
                div()
                    .id((id, 0usize))
                    .flex_1()
                    .min_w_0()
                    .h(px(32.))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(c.control_border)
                    .text_sm()
                    .text_color(c.muted)
                    .role(Role::TextInput)
                    .aria_label(SharedString::from(format!("Folder: {}", path.display())))
                    .child(div().truncate().child(path.display().to_string())),
            )
            .child(self.settings_button(id, "Browse…", true, c, cx, move |this, w, cx| this.pick_setting_folder(which, w, cx)))
            .into_any_element()
    }

    /// The header of an expander card: shows a summary and toggles its rows.
    fn expander(&self, key: &'static str, first: Row, summary: String, c: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let open = self.settings_expanded.contains(key);
        let title = first.title.clone();
        div()
            .id(key)
            .focusable()
            .tab_stop(true)
            .role(Role::Button)
            .aria_label(SharedString::from(format!("{title}, {summary}")))
            .aria_expanded(open)
            .cursor_pointer()
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(c.ring))
            .hover(move |d| d.bg(c.control_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_settings_expander(key, cx)))
            .child(
                first
                    .control(
                        h_flex()
                            .gap_3()
                            .text_sm()
                            .text_color(c.muted)
                            .child(summary)
                            .child(icon(if open { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" }).xsmall()),
                    )
                    .render(c, false),
            )
    }

    /// A small icon button for list rows.
    fn row_button(
        &self,
        id: (&'static str, usize),
        icon_path: &'static str,
        label: String,
        enabled: bool,
        c: Palette,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        self.control_style(id, c, enabled)
            .role(Role::Button)
            .aria_label(SharedString::from(label.clone()))
            .flex_shrink_0()
            .px_2()
            .when(!enabled, |d| d.opacity(0.4))
            .tooltip(crate::view::tip(label.clone()))
            .child(icon(icon_path).small())
            .when(enabled, |d| d.on_click(cx.listener(move |this, _, w, cx| on(this, w, cx))))
    }

    /// Settings › Collections: the list (show / hide, reorder, rename, delete) and the chosen
    /// collection's folders (add, reorder, remove).
    fn collection_cards(&self, c: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Prefs>();
        let collections = p.collections.clone();
        let editing = p.resolve_collection(self.settings_collection);
        let n = collections.len();
        let sub = || h_flex().pl(px(56.)).pr_4().py_2().gap_2().bg(c.sub).border_t_1().border_color(c.border).text_sm();

        let mut list = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(
            row("icons/layers.svg", "Collections", "Each shown collection is a section of the navigation pane. Click its heading to collapse it.")
                .control(self.settings_button("collection-new", "New collection…", true, c, cx, |this, w, cx| this.prompt_new_collection(Vec::new(), w, cx)))
                .render(c, false),
        );
        for (i, w) in collections.iter().enumerate() {
            let id = w.id;
            let count = w.folders.len();
            let detail = crate::explorer::items_text(count);
            let shown = !w.hidden;
            let selected = id == editing;
            let name = w.name.clone();
            let (ws_icon, tint) = (w.icon_path(), Explorer::collection_tint(w).unwrap_or(c.muted));
            list = list.child(
                sub()
                    .when(selected, |d| d.bg(c.control_hover))
                    .child(
                        h_flex()
                            .id(("collection-pick", i))
                            .focusable()
                            .tab_stop(true)
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!("{name}, {detail}. Edit its folders")))
                            .aria_selected(selected)
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .cursor_pointer()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(transparent_black())
                            .focus_visible(move |s| s.border_color(c.ring))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings_collection = id;
                                cx.notify();
                            }))
                            .child(icon(ws_icon).small().text_color(tint).flex_shrink_0())
                            .child(div().min_w_0().truncate().when(selected, |d| d.font_weight(FontWeight::SEMIBOLD)).child(name.clone()))
                            .child(div().text_xs().text_color(c.muted).flex_shrink_0().child(detail)),
                    )
                    .child(self.switch(("collection-shown", i), &format!("Show {name} in the sidebar"), shown, true, c, cx, move |this, on, _, cx| {
                        this.set_collection_hidden(id, !on, cx)
                    }))
                    .child(self.row_button(("collection-up", i), "icons/arrow-up.svg", format!("Move {name} up"), i > 0, c, cx, move |this, _, cx| {
                        this.move_collection(i, i - 1, cx)
                    }))
                    .child(self.row_button(("collection-down", i), "icons/arrow-down.svg", format!("Move {name} down"), i + 1 < n, c, cx, move |this, _, cx| {
                        this.move_collection(i, i + 1, cx)
                    }))
                    .child(self.row_button(("collection-rename", i), "icons/pencil.svg", format!("Rename {name}"), true, c, cx, move |this, w, cx| {
                        this.prompt_rename_collection(id, w, cx)
                    }))
                    .child(
                        self.control_style(("collection-look", i), c, true)
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!("Colour and icon of {name}")))
                            .flex_shrink_0()
                            .px_2()
                            .child(icon("icons/palette.svg").small())
                            .on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| {
                                let at = if ev.position() == Point::default() { this.cursor_menu_position() } else { ev.position() };
                                this.open_collection_look_menu(id, at, w, cx)
                            })),
                    )
                    .child(self.row_button(("collection-delete", i), "icons/trash.svg", format!("Delete {name}"), n > 1, c, cx, move |this, w, cx| {
                        this.confirm_delete_collection(id, w, cx)
                    })),
            );
        }
        list = list.child(sub().child(div().text_xs().text_color(c.muted).child(
            "Deleting a collection only forgets its list; the folders themselves aren't changed. The last collection can't be deleted.",
        )));

        let Some(w) = collections.iter().find(|w| w.id == editing) else { return vec![list.into_any_element()] };
        let (id, name, folders) = (w.id, w.name.clone(), w.folders.clone());
        let m = folders.len();
        let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(
            row("icons/folder.svg", format!("Items in {name}"), "Shown in this order in the sidebar. Files and folders on drives or shares that aren't available are kept.")
                .control(
                    h_flex()
                        .gap_2()
                        .child(self.settings_button("collection-add-folder", "Add folder…", true, c, cx, move |this, w, cx| this.pick_collection_folder(id, w, cx)))
                        .child(self.settings_button("collection-add-file", "Add file…", true, c, cx, move |this, w, cx| this.pick_collection_file(id, w, cx))),
                )
                .render(c, false),
        );
        if folders.is_empty() {
            group = group.child(sub().text_color(c.muted).child("Nothing yet. Drag files or folders onto the collection's heading in the sidebar, or use Add folder… / Add file…"));
        }
        for (j, f) in folders.into_iter().enumerate() {
            let label = f.display().to_string();
            let short = crate::explorer::folder_label(&f);
            let gone = f.clone();
            let missing = self.folder_missing(&f);
            let is_file = w.is_file(&f);
            group = group.child(
                sub()
                    .when(missing, |d| d.opacity(0.55))
                    .child(icon(if is_file { "icons/file.svg" } else { "icons/folder.svg" }).small().text_color(c.muted).flex_shrink_0())
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when(missing, |d| d.child(div().text_xs().text_color(c.muted).flex_shrink_0().child("Not available")))
                    .child(self.row_button(("collection-folder-up", j), "icons/arrow-up.svg", format!("Move {short} up"), j > 0, c, cx, move |this, _, cx| {
                        this.move_collection_folder(id, j, j - 1, cx)
                    }))
                    .child(self.row_button(("collection-folder-down", j), "icons/arrow-down.svg", format!("Move {short} down"), j + 1 < m, c, cx, move |this, _, cx| {
                        this.move_collection_folder(id, j, j + 1, cx)
                    }))
                    .child(self.row_button(("collection-folder-remove", j), "icons/x.svg", format!("Remove {short} from {name}"), true, c, cx, move |this, _, cx| {
                        this.remove_from_collection(id, gone.clone(), cx)
                    })),
            );
        }
        vec![list.into_any_element(), group.into_any_element()]
    }

    /// Settings › Quickdraw › Web searches: the providers (on / off, reorder, edit, delete) and
    /// the fallback search.
    fn web_search_card(&self, locked: bool, c: Palette, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let scale = window.scale_factor();
        let p = cx.global::<Prefs>();
        let providers = p.web_providers.clone();
        let fallback = p.web_fallback_provider().map_or_else(|| "Off".to_string(), |w| w.title.clone());
        let n = providers.len();
        let summary = match n {
            0 => "None".to_string(),
            1 => "1 site".to_string(),
            n => format!("{n} sites"),
        };
        let header = self.expander(
            "web-searches",
            row("icons/globe.svg", "Web searches", "Type a keyword, a space and your search to search a website").enabled(!locked),
            summary,
            c,
            cx,
        );
        let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(header);
        if !self.settings_expanded.contains("web-searches") {
            return group.into_any_element();
        }
        let sub = || h_flex().pl(px(56.)).pr_4().py_2().gap_2().bg(c.sub).border_t_1().border_color(c.border).text_sm();
        if providers.is_empty() {
            group = group.child(sub().text_color(c.muted).child("No web searches yet. Add one for each site you search often."));
        }
        for (i, w) in providers.iter().enumerate() {
            let (id, title) = (w.id, w.title.clone());
            group = group.child(
                sub()
                    .when(locked, |d| d.opacity(0.45))
                    .child(crate::launcher::web_icon(&w.icon, 16., c.muted, scale, cx))
                    .child(div().min_w_0().truncate().when(!w.enabled, |d| d.text_color(c.muted)).child(title.clone()))
                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(c.muted).child(w.keyword.clone()))
                    .child(self.switch(("web-enabled", i), &format!("Search {title}"), w.enabled, !locked, c, cx, move |this, on, _, cx| {
                        this.set_web_provider_enabled(id, on, cx)
                    }))
                    .child(self.row_button(("web-up", i), "icons/arrow-up.svg", format!("Move {title} up"), !locked && i > 0, c, cx, move |this, _, cx| {
                        this.move_web_provider(i, i - 1, cx)
                    }))
                    .child(self.row_button(("web-down", i), "icons/arrow-down.svg", format!("Move {title} down"), !locked && i + 1 < n, c, cx, move |this, _, cx| {
                        this.move_web_provider(i, i + 1, cx)
                    }))
                    .child(self.row_button(("web-edit", i), "icons/pencil.svg", format!("Edit {title}"), !locked, c, cx, move |this, w, cx| {
                        this.prompt_edit_web_provider(id, w, cx)
                    }))
                    .child(self.row_button(("web-delete", i), "icons/trash.svg", format!("Delete {title}"), !locked, c, cx, move |this, w, cx| {
                        this.confirm_delete_web_provider(id, w, cx)
                    })),
            );
        }
        group = group.child(
            sub()
                .child(div().flex_1().min_w_0().text_xs().text_color(c.muted).child("Searches open in your default browser. What you search for isn't saved."))
                .child(self.settings_button("web-add", "Add web search…", !locked, c, cx, |this, w, cx| this.prompt_new_web_provider(w, cx))),
        );
        group = group.child(
            sub_row("Fallback search", "Offered at the end of every search without a keyword")
                .enabled(!locked && n > 0)
                .control(self.combo("web-fallback", "Fallback web search", fallback, !locked && n > 0, c, cx))
                .render(c, true)
                .border_t_1()
                .border_color(c.border),
        );
        group.into_any_element()
    }

    pub fn render_settings(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Palette::new(cx);
        let query = self.settings_query(cx);
        let hit = |texts: &[&str]| query.is_empty() || texts.iter().any(|t| t.to_lowercase().contains(&query));
        let p = cx.global::<Prefs>();
        let resident = cx.global::<crate::Resident>();
        let primary = resident.primary;
        let hotkey_error = resident.hotkey_error.clone();
        let startup = p.startup.clone();
        let new_tab = p.new_tab.clone();
        let theme = p.theme;
        let text_size = p.text_size;
        let accent = p.accent;
        let (restore_tabs, show_ext, show_boxes, show_thumbs) = (p.restore_tabs, p.show_extensions, p.show_checkboxes, p.show_thumbnails);
        let (show_hidden, show_protected, tree_follow, show_network) = (p.show_hidden, p.show_protected && p.show_hidden, p.tree_follow, p.show_network);
        let (background, autostart) = (p.run_in_background, p.start_with_windows && p.run_in_background);
        let (file_manager, dialog_jump) = (p.default_file_manager, p.dialog_jump);
        let hotkey = if hotkey_is_custom(p) { format!("Custom: {}", p.hotkey) } else { p.hotkey.clone() };
        let excludes = p.index_excludes.clone();
        let exclude_exts = p.index_exclude_exts.clone();
        let exclude_names = p.index_exclude_names.clone();
        let (preview_pane, details_pane, show_command_bar) = (p.preview_pane, p.details_pane, p.show_command_bar);
        let (peek_autoplay, peek_repeat, peek_muted, peek_fullscreen, peek_remember, peek_fade) =
            (p.peek_autoplay, p.peek_repeat, p.peek_muted, p.peek_fullscreen, p.peek_remember_size, p.peek_fade);
        let roots = self.index_roots(p);
        let mut sections = Vec::new();

        // ---- General
        let mut cards = Vec::new();
        if hit(&["Open Folio to", "startup start in home this pc last location folder"]) {
            let value = match &startup {
                Startup::Home => "Home",
                Startup::ThisPc => "This PC",
                Startup::LastLocation => "Last location",
                Startup::Folder(_) => "A specific folder…",
            };
            let first = row("icons/folder-open.svg", "Open Folio to", "Where a new window starts when no tabs are restored")
                .control(self.combo("startup", "Open Folio to", value.into(), true, c, cx));
            let nested = match &startup {
                Startup::Folder(f) => vec![self.folder_row("startup-browse", f, FolderSetting::Startup, c, cx)],
                _ => Vec::new(),
            };
            cards.push(card(c, first, nested));
        }
        if hit(&["Restore tabs from last session", "session reopen startup"]) {
            let first = row("icons/rotate-ccw.svg", "Restore tabs from last session", "Reopen the tabs you had open; takes priority over the location above")
                .control(self.switch("restore-tabs", "Restore tabs from last session", restore_tabs, true, c, cx, |this, on, _, cx| {
                    this.update_prefs(cx, |p| p.restore_tabs = on)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["New tabs open to", "Ctrl+T new tab current folder home this pc"]) {
            let value = match &new_tab {
                NewTabTarget::CurrentFolder => "Current folder",
                NewTabTarget::Home => "Home",
                NewTabTarget::ThisPc => "This PC",
                NewTabTarget::Folder(_) => "A specific folder…",
            };
            let first = row("icons/plus.svg", "New tabs open to", "Where Ctrl+T and the + button open a new tab")
                .control(self.combo("new-tab", "New tabs open to", value.into(), true, c, cx));
            let nested = match &new_tab {
                NewTabTarget::Folder(f) => vec![self.folder_row("new-tab-browse", f, FolderSetting::NewTab, c, cx)],
                _ => Vec::new(),
            };
            cards.push(card(c, first, nested));
        }
        sections.push(Section { id: "general", title: "General", cards });

        // ---- Appearance
        let mut cards = Vec::new();
        if hit(&["App theme", "dark light mode colour color system"]) {
            let value = match theme {
                ThemePref::System => "Use system setting",
                ThemePref::Light => "Light",
                ThemePref::Dark => "Dark",
            };
            let first = row("icons/palette.svg", "App theme", "Light, dark, or follow Windows' app mode")
                .control(self.combo("theme", "App theme", value.into(), true, c, cx));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Text size", "font size sidebar file pane small medium large"]) {
            let first = row("icons/type.svg", "Text size", "Adjust text in the sidebar and file pane")
                .control(self.combo("text-size", "Text size", text_size.label().into(), true, c, cx));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Accent color", "colour highlight toggle blue teal green purple pink red orange yellow graphite"]) {
            let dark = cx.theme().mode.is_dark();
            let first = row("icons/paintbrush.svg", "Accent color", "Toggles, focused text boxes and other highlights");
            let mut swatches = h_flex().flex_wrap().gap_2();
            for (i, a) in crate::prefs::AccentColor::ALL.into_iter().enumerate() {
                let selected = a == accent;
                let fill: Hsla = rgb(a.rgb(dark)).into();
                swatches = swatches.child(
                    div()
                        .id(("accent", i))
                        .focusable()
                        .tab_stop(true)
                        .role(Role::RadioButton)
                        .aria_label(a.label())
                        .aria_selected(selected)
                        .size(px(32.))
                        .p(px(2.))
                        .rounded_full()
                        .border_2()
                        .border_color(if selected { c.fg } else { gpui::transparent_black() })
                        .cursor_pointer()
                        .focus_visible(move |s| s.border_color(c.ring))
                        .tooltip(crate::view::tip(a.label()))
                        .child(
                            h_flex()
                                .size_full()
                                .rounded_full()
                                .justify_center()
                                .bg(fill)
                                .when(selected, |d| d.child(icon("icons/check.svg").xsmall().text_color(c.on_accent))),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_prefs(cx, |p| p.accent = a);
                            this.announce(format!("Accent color: {}", a.label()));
                        })),
                );
            }
            cards.push(card(c, first, vec![indented(c).child(swatches).into_any_element()]));
        }
        let toggles: [(&'static str, &'static str, &'static str, &'static str, bool, fn(&mut Prefs, bool)); 3] = [
            ("show-ext", "icons/file-type.svg", "Show file name extensions", "Display .txt, .jpg and other extensions after file names", show_ext, |p, on| {
                p.show_extensions = on
            }),
            ("show-boxes", "icons/square-check.svg", "Show item check boxes", "Select items with check boxes in the file list", show_boxes, |p, on| {
                p.show_checkboxes = on
            }),
            ("show-thumbs", "icons/image.svg", "Show thumbnails", "Preview pictures and videos instead of showing file type icons", show_thumbs, |p, on| {
                p.show_thumbnails = on
            }),
        ];
        for (id, ico, title, desc, value, set) in toggles {
            if hit(&[title, desc]) {
                let first = row(ico, title, desc).control(self.switch(id, title, value, true, c, cx, move |this, on, _, cx| this.update_prefs(cx, |p| set(p, on))));
                cards.push(card(c, first, Vec::new()));
            }
        }
        if hit(&["Show command bar", "Ctrl+Shift+B toolbar new cut copy paste sort view"]) {
            let first = row("icons/panel-top.svg", "Show command bar", "Ctrl+Shift+B · New, Cut, Copy, Sort, View and more above the file list")
                .control(self.switch("command-bar", "Show command bar", show_command_bar, true, c, cx, |this, _, w, cx| {
                    this.toggle_command_bar(&ToggleCommandBar, w, cx)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Show preview pane", "Alt+P pane preview"]) {
            let first = row("icons/panel-right.svg", "Show preview pane", "Alt+P · a preview of the selected file beside the list")
                .control(self.switch("preview-pane", "Show preview pane", preview_pane, true, c, cx, |this, _, w, cx| this.toggle_preview(&TogglePreview, w, cx)));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Show details pane", "Alt+Shift+P pane properties"]) {
            let first = row("icons/panel-right-open.svg", "Show details pane", "Alt+Shift+P · size, dates and other details of the selected item")
                .control(self.switch("details-pane", "Show details pane", details_pane, true, c, cx, |this, _, w, cx| {
                    this.toggle_details_pane(&ToggleDetailsPane, w, cx)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        sections.push(Section { id: "appearance", title: "Appearance", cards });

        // ---- Files and folders
        let mut cards = Vec::new();
        if hit(&["Show hidden files and folders", "Ctrl+H", "Show protected operating system files", "system"]) {
            let first = row("icons/eye.svg", "Show hidden files and folders", "Ctrl+H")
                .control(self.switch("show-hidden", "Show hidden files and folders", show_hidden, true, c, cx, |this, _, w, cx| {
                    this.toggle_hidden(&ToggleHidden, w, cx)
                }));
            let mut nested = vec![
                sub_row("Show protected operating system files", "Hidden files that Windows marks as system files")
                    .enabled(show_hidden)
                    .control(self.switch("show-protected", "Show protected operating system files", show_protected, show_hidden, c, cx, |this, _, w, cx| {
                        this.toggle_protected(&ToggleProtected, w, cx)
                    }))
                    .render(c, true)
                    .into_any_element(),
            ];
            if show_protected {
                nested.push(
                    div()
                        .pl(px(56.))
                        .pr_4()
                        .py_3()
                        .bg(c.sub)
                        .child(info_bar(c, true, "Deleting or editing these files can make Windows unusable.", None))
                        .into_any_element(),
                );
            }
            cards.push(card(c, first, nested));
        }
        if hit(&["Expand navigation pane to current folder", "tree sidebar"]) {
            let first = row("icons/folder-tree.svg", "Expand navigation pane to current folder", "Open the folder tree down to the folder you're in")
                .control(self.switch("tree-follow", "Expand navigation pane to current folder", tree_follow, true, c, cx, |this, on, _, cx| {
                    this.set_tree_follow(on, cx)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Show Network in the navigation pane", "sidebar server share smb open a server"]) {
            let first = row("icons/network.svg", "Show Network in the navigation pane", "The \"Open a server…\" entry for browsing \\\\server shares")
                .control(self.switch("show-network", "Show Network in the navigation pane", show_network, true, c, cx, |this, on, _, cx| {
                    this.update_prefs(cx, |p| p.show_network = on)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        sections.push(Section { id: "files", title: "Files and folders", cards });

        // ---- Collections
        let mut cards = Vec::new();
        if hit(&["Collections", "collection group folders files pinned sidebar show hide rename delete reorder"]) {
            cards.extend(self.collection_cards(c, cx));
        }
        sections.push(Section { id: "collections", title: "Collections", cards });

        // ---- Peek
        let mut cards = Vec::new();
        let peek_toggles: [(&'static str, &'static str, &'static str, &'static str, bool, fn(&mut Prefs, bool)); 5] = [
            ("peek-autoplay", "icons/play.svg", "Play audio and video automatically", "Media starts as soon as Peek opens; otherwise press Play", peek_autoplay, |p, on| {
                p.peek_autoplay = on
            }),
            ("peek-repeat", "icons/repeat.svg", "Repeat media", "Audio and video start over when they end", peek_repeat, |p, on| p.peek_repeat = on),
            ("peek-muted", "icons/volume-x.svg", "Start muted", "Media opens with the sound off; unmute from the playback bar", peek_muted, |p, on| {
                p.peek_muted = on
            }),
            ("peek-fullscreen", "icons/maximize-2.svg", "Open in full screen", "Peek fills the screen instead of opening as a window", peek_fullscreen, |p, on| {
                p.peek_fullscreen = on
            }),
            ("peek-fade", "icons/blend.svg", "Fade between items", "Images, text and documents fade in as Peek moves to them (not video)", peek_fade, |p, on| {
                p.peek_fade = on
            }),
        ];
        for (id, ico, title, desc, value, set) in peek_toggles {
            if hit(&[title, desc, "Peek media"]) {
                let first = row(ico, title, desc).control(self.switch(id, title, value, true, c, cx, move |this, on, _, cx| this.update_prefs(cx, |p| set(p, on))));
                cards.push(card(c, first, Vec::new()));
            }
        }
        if hit(&["Volume", "Peek sound audio"]) {
            let first = row("icons/volume-2.svg", "Volume", "Playback volume; also changes with Peek's volume slider").control(self.volume_slider(self.peek_volume, c, cx));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Remember Peek's size", "Peek window resize"]) {
            let first = row("icons/scaling.svg", "Remember Peek's size", "Keep the size you drag Peek to, also after a restart")
                .control(self.switch("peek-remember", "Remember Peek's size", peek_remember, true, c, cx, |this, on, _, cx| this.set_peek_remember_size(on, cx)));
            cards.push(card(c, first, Vec::new()));
        }
        sections.push(Section { id: "peek", title: "Peek", cards });

        // ---- Quickdraw
        let mut cards = Vec::new();
        let locked = !primary || !background;
        let quickdraw_words = ["Quickdraw", "search palette index shortcut hotkey drives excluded folders folder names node_modules file types extensions re-index"];
        if hit(&quickdraw_words) {
            if !primary {
                cards.push(info_bar(c, false, "These settings are managed by the Folio that's already running.", None).into_any_element());
            } else if !background {
                let turn_on = self.settings_button("quickdraw-turn-on", "Turn on", true, c, cx, |this, _, cx| this.set_run_in_background(true, cx));
                cards.push(info_bar(c, false, "Quickdraw needs Folio running in the background.", Some(turn_on.into_any_element())).into_any_element());
            }
        }
        if hit(&["Shortcut", "Quickdraw hotkey keyboard Alt+Space"]) {
            let first = row("icons/keyboard.svg", "Shortcut", "Opens Quickdraw from anywhere in Windows")
                .enabled(!locked)
                .control(self.combo("hotkey", "Quickdraw shortcut", hotkey, !locked, c, cx));
            let nested = match hotkey_error.filter(|_| !locked) {
                Some(problem) => vec![div().pl(px(56.)).pr_4().py_3().bg(c.sub).child(info_bar(c, true, problem, None)).into_any_element()],
                None => Vec::new(),
            };
            cards.push(card(c, first, nested));
        }
        if hit(&["Web searches", "Quickdraw web search keyword provider site browser google youtube fallback"]) {
            cards.push(self.web_search_card(locked, c, window, cx));
        }
        let drives: Vec<_> = self.drives.iter().filter(|d| d.connected && matches!(d.kind, DriveKind::Fixed | DriveKind::Removable)).cloned().collect();
        if hit(&["Indexed locations", "Quickdraw drives index"]) {
            let indexed = drives.iter().filter(|d| roots.iter().any(|r| fs::same_path_lexical(r, &d.root))).count();
            let summary = format!("{indexed} of {} drive{}", drives.len(), if drives.len() == 1 { "" } else { "s" });
            let header = self.expander("indexed", row("icons/hard-drive.svg", "Indexed locations", "Drives Quickdraw searches").enabled(!locked), summary, c, cx);
            let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(header);
            if self.settings_expanded.contains("indexed") {
                for (i, d) in drives.iter().enumerate() {
                    let on = roots.iter().any(|r| fs::same_path_lexical(r, &d.root));
                    let root = d.root.clone();
                    let name = d.display_name();
                    let free = d.free.map(|f| format!("{} free", fs::format_size(f))).unwrap_or_default();
                    let check = div()
                        .id(("index-drive", i))
                        .focusable()
                        .tab_stop(!locked)
                        .role(Role::CheckBox)
                        .aria_label(SharedString::from(format!("Index {name}")))
                        .aria_toggled(if on { Toggled::True } else { Toggled::False })
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_3()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(transparent_black())
                        .focus_visible(move |s| s.border_color(c.ring))
                        .when(locked, |d| d.opacity(0.45))
                        .when(!locked, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.toggle_index_root(root.clone(), cx))))
                        .child(
                            div()
                                .size(px(18.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.))
                                .border_1()
                                .when(on, |d| d.bg(c.accent).border_color(c.accent).child(icon("icons/check.svg").xsmall().text_color(c.on_accent)))
                                .when(!on, |d| d.border_color(c.muted)),
                        )
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(name))
                        .child(div().flex_shrink_0().text_xs().text_color(c.muted).child(free));
                    group = group.child(h_flex().pl(px(56.)).pr_4().py_2p5().bg(c.sub).border_t_1().border_color(c.border).child(check));
                }
            }
            cards.push(group.into_any_element());
        }
        if hit(&["Excluded folders", "Quickdraw exclude leave out"]) {
            let summary = match excludes.len() {
                0 => "None".to_string(),
                1 => "1 folder".to_string(),
                n => format!("{n} folders"),
            };
            let header = self.expander("excluded", row("icons/folder-x.svg", "Excluded folders", "Folders Quickdraw leaves out").enabled(!locked), summary, c, cx);
            let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(header);
            if self.settings_expanded.contains("excluded") {
                let sub = || h_flex().pl(px(56.)).pr_4().py_2p5().gap_3().bg(c.sub).border_t_1().border_color(c.border).text_sm();
                if excludes.is_empty() {
                    group = group.child(sub().text_color(c.muted).child("No folders are excluded."));
                }
                for (i, x) in excludes.into_iter().enumerate() {
                    let label = x.display().to_string();
                    let remove = self
                        .control_style(("exclude-remove", i), c, !locked)
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!("Remove {label}")))
                        .flex_shrink_0()
                        .child("Remove")
                        .when(!locked, |d| d.on_click(cx.listener(move |this, _, _, cx| this.toggle_search_exclude(x.clone(), cx))));
                    group = group.child(
                        sub()
                            .child(icon("icons/folder.svg").small().text_color(c.muted).flex_shrink_0())
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .child(remove),
                    );
                }
                group = group.child(
                    sub()
                        .child(div().flex_1().min_w_0().text_xs().text_color(c.muted).child("Windows' system folders are always left out."))
                        .child(self.settings_button("exclude-add", "Add folder…", !locked, c, cx, |this, w, cx| {
                            this.pick_setting_folder(FolderSetting::Exclude, w, cx)
                        })),
                );
            }
            cards.push(group.into_any_element());
        }
        if hit(&["Excluded folder names", "Quickdraw exclude leave out folders names anywhere node_modules"]) {
            let summary = match exclude_names.len() {
                0 => "None".to_string(),
                1 => "1 name".to_string(),
                n => format!("{n} names"),
            };
            let header = self.expander("excluded-names", row("icons/folder-x.svg", "Excluded folder names", "Folders Quickdraw leaves out wherever they are").enabled(!locked), summary, c, cx);
            let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(header);
            if self.settings_expanded.contains("excluded-names") {
                let query = self.exclude_name_filter.read(cx).value().to_string();
                let shown: Vec<(String, String)> =
                    crate::prefs::filter_names(&exclude_names, &query).into_iter().map(|n| (n.clone(), n.clone())).collect();
                let pills = PillList {
                    id: "exclude-name",
                    filter: &self.exclude_name_filter,
                    shown,
                    total: exclude_names.len(),
                    query: &query,
                    none: "No folder names are excluded.",
                    noun: "names",
                    remove: Self::remove_search_exclude_name,
                };
                group = group.children(self.pill_list(pills, locked, c, window, cx));
                let typed = !self.exclude_name_input.read(cx).value().trim().is_empty();
                group = group.child(
                    indented(c)
                        .child(div().flex_1().min_w_0().child(self.fluent_input(Input::new(&self.exclude_name_input).h(px(32.)).disabled(locked), &self.exclude_name_input, window, cx)))
                        .child(self.settings_button("exclude-name-add", "Add", !locked && typed, c, cx, |this, w, cx| this.add_search_exclude_names(w, cx))),
                );
            }
            cards.push(group.into_any_element());
        }
        if hit(&["Excluded file types", "Quickdraw exclude leave out extensions formats"]) {
            let summary = match exclude_exts.len() {
                0 => "None".to_string(),
                1 => "1 type".to_string(),
                n => format!("{n} types"),
            };
            let header = self.expander("excluded-exts", row("icons/file-x.svg", "Excluded file types", "Files Quickdraw leaves out by extension").enabled(!locked), summary, c, cx);
            let mut group = v_flex().bg(c.card).border_1().border_color(c.border).rounded(px(4.)).overflow_hidden().child(header);
            if self.settings_expanded.contains("excluded-exts") {
                let query = self.exclude_ext_filter.read(cx).value().to_string();
                let shown: Vec<(String, String)> =
                    crate::prefs::filter_extensions(&exclude_exts, &query).into_iter().map(|e| (format!(".{e}"), e.clone())).collect();
                let pills = PillList {
                    id: "exclude-ext",
                    filter: &self.exclude_ext_filter,
                    shown,
                    total: exclude_exts.len(),
                    query: &query,
                    none: "No file types are excluded.",
                    noun: "types",
                    remove: Self::remove_search_exclude_ext,
                };
                group = group.children(self.pill_list(pills, locked, c, window, cx));
                let typed = !self.exclude_ext_input.read(cx).value().trim().is_empty();
                group = group.child(
                    indented(c)
                        .child(div().flex_1().min_w_0().child(self.fluent_input(Input::new(&self.exclude_ext_input).h(px(32.)).disabled(locked), &self.exclude_ext_input, window, cx)))
                        .child(self.settings_button("exclude-ext-add", "Add", !locked && typed, c, cx, |this, w, cx| this.add_search_exclude_exts(w, cx))),
                );
            }
            cards.push(group.into_any_element());
        }
        if hit(&["Search index", "Quickdraw re-index status"]) {
            let (status, busy) = self.settings_index.clone().unwrap_or_else(|| ("Quickdraw is off".into(), false));
            let first = row(if busy { "icons/loader-circle.svg" } else { "icons/database.svg" }, "Search index", status)
                .enabled(!locked)
                .control(self.settings_button("reindex", "Re-index now", !locked && !busy, c, cx, |this, _, cx| this.reindex(cx)));
            cards.push(card(c, first, Vec::new()));
        }
        sections.push(Section { id: "quickdraw", title: "Quickdraw", cards });

        // ---- Background
        let mut cards = Vec::new();
        if hit(&["Keep Folio running in the notification area", "Start with Windows", "background tray autostart sign in"]) {
            if !primary {
                cards.push(info_bar(c, false, "These settings are managed by the Folio that's already running.", None).into_any_element());
            }
            let first = row("icons/app-window.svg", "Keep Folio running in the notification area", "Closing the last window keeps Folio in the tray. Needed for Quickdraw.")
                .enabled(primary)
                .control(self.switch("run-background", "Keep Folio running in the notification area", background, primary, c, cx, |this, on, _, cx| {
                    this.set_run_in_background(on, cx)
                }));
            let nested = vec![
                sub_row("Start with Windows", "Start in the background when you sign in")
                    .enabled(primary && background)
                    .control(self.switch("autostart", "Start with Windows", autostart, primary && background, c, cx, |this, on, _, cx| {
                        this.set_start_with_windows(on, cx)
                    }))
                    .render(c, true)
                    .into_any_element(),
            ];
            cards.push(card(c, first, nested));
        }
        sections.push(Section { id: "background", title: "Background", cards });

        // ---- Windows integration
        let mut cards = Vec::new();
        if hit(&["Open folders in Folio", "default file manager explorer win+e replace folders drives"]) {
            let first = row("icons/folder-open.svg", "Open folders in Folio", "Win+E and folders opened from other apps open in Folio instead of File Explorer")
                .enabled(primary)
                .control(self.switch("default-file-manager", "Open folders in Folio", file_manager, primary, c, cx, |this, on, _, cx| {
                    this.set_default_file_manager(on, cx)
                }));
            cards.push(card(c, first, Vec::new()));
        }
        if hit(&["Use Folio in Open and Save dialogs", "file dialog attach upload ctrl+g jump browse"]) {
            let first = row(
                "icons/folder-input.svg",
                "Use Folio in Open and Save dialogs",
                "In another app's Open or Save dialog, Ctrl+G goes to the folder open in Folio, and Quickdraw results go into the dialog. Needs Folio in the notification area.",
            )
            .enabled(primary && background)
            .control(self.switch("dialog-jump", "Use Folio in Open and Save dialogs", dialog_jump, primary && background, c, cx, |this, on, _, cx| {
                this.set_dialog_jump(on, cx)
            }));
            cards.push(card(c, first, Vec::new()));
        }
        sections.push(Section { id: "integration", title: "Windows integration", cards });

        // ---- About
        let mut cards = Vec::new();
        if hit(&["About Folio", "version update updates check download restart release"]) {
            use crate::update::Status;
            let status = cx.global::<crate::update::Updater>().status.clone();
            let ready = matches!(status, Status::Ready { .. });
            let own = (cx.entity_id(), self.running_ops());
            let blocker = if ready { crate::update::restart_blocker(cx, Some(own)) } else { None };
            let (desc, label, enabled): (String, &'static str, bool) = match &status {
                Status::NotInstalled => ("Updates work in the copy installed with Setup.exe".into(), "Check for updates", false),
                Status::Idle => ("Folio checks for updates automatically".into(), "Check for updates", true),
                Status::Checking => ("Checking for updates…".into(), "Checking…", false),
                Status::UpToDate => ("You're up to date".into(), "Check for updates", true),
                Status::Downloading { version, percent } => (format!("Downloading Folio {version}… {percent}%"), "Downloading…", false),
                Status::Ready { version } => (format!("Folio {version} is ready. Folio closes and restarts with the new version."), "Restart now", blocker.is_none()),
                Status::Failed(why) => (why.clone(), "Try again", true),
            };
            let button = self.settings_button("update", label, enabled, c, cx, move |_, _, cx| {
                if ready {
                    cx.defer(crate::update::restart_to_update);
                } else {
                    cx.defer(crate::update::check);
                }
            });
            let first = row("icons/info.svg", format!("Folio {}", crate::update::VERSION), desc).control(button);
            let nested = match blocker.filter(|_| ready) {
                Some(why) => vec![div().pl(px(56.)).pr_4().py_3().bg(c.sub).child(info_bar(c, true, why, None)).into_any_element()],
                None => Vec::new(),
            };
            cards.push(card(c, first, nested));
        }
        if hit(&["Developed by", "about author credits Vee Jay M. Omisol"]) {
            cards.push(card(c, row("icons/user.svg", "Developed by", "Vee Jay M. Omisol"), Vec::new()));
        }
        sections.push(Section { id: "about", title: "About", cards });

        let searching = !query.is_empty();
        let page = self.settings_page;
        // Category list, like Windows Settings: every section, the open one marked.
        let nav = sections.iter().map(|s| {
            let id = s.id;
            let selected = !searching && id == page;
            let matches = !s.cards.is_empty();
            div()
                .id(SharedString::from(format!("settings-nav-{id}")))
                .focusable()
                .tab_stop(true)
                .role(Role::Tab)
                .aria_label(s.title)
                .aria_selected(selected)
                .relative()
                .h(px(36.))
                .px_3()
                .flex()
                .items_center()
                .gap_3()
                .rounded(px(4.))
                .text_sm()
                .cursor_pointer()
                .border_1()
                .border_color(transparent_black())
                .focus_visible(move |st| st.border_color(c.ring))
                .when(selected, |d| d.bg(c.control_hover))
                .when(!selected, |d| d.hover(move |d| d.bg(c.control_hover)))
                .when(searching && !matches, |d| d.opacity(0.45))
                .on_click(cx.listener(move |this, _, w, cx| this.open_settings_page(id, w, cx)))
                .when(selected, |d| {
                    d.child(div().absolute().left(px(-1.)).top(px(9.)).w(px(3.)).h(px(16.)).rounded_full().bg(c.accent))
                })
                .child(icon(section_icon(id)).small().text_color(c.fg))
                .child(s.title)
        });
        let side = v_flex()
            .w(px(240.))
            .flex_shrink_0()
            .h_full()
            .pt_6()
            .px_3()
            .gap_1()
            .child(div().px_1().pb_3().text_size(px(20.)).font_weight(FontWeight::SEMIBOLD).child("Settings"))
            .child(div().pb_2().child(self.fluent_input(
                Input::new(&self.settings_filter).prefix(icon("icons/search.svg").small().text_color(c.muted)),
                &self.settings_filter,
                window,
                cx,
            )))
            .children(nav);

        // The open category, or every match while searching (each under its heading).
        let shown: Vec<Section> = if searching {
            sections.into_iter().filter(|s| !s.cards.is_empty()).collect()
        } else {
            sections.into_iter().filter(|s| s.id == page).collect()
        };
        let empty = (searching && shown.is_empty()).then(|| {
            div().text_sm().text_color(c.muted).child(format!("No settings match “{}”.", self.settings_filter.read(cx).value()))
        });
        let groups = shown.into_iter().map(|s| {
            v_flex()
                .id(s.id)
                .w_full()
                .max_w(px(1000.))
                .pb_6()
                .gap_2()
                .role(Role::Group)
                .aria_label(s.title)
                .child(div().pb_2().text_size(px(if searching { 16. } else { 20. })).font_weight(FontWeight::SEMIBOLD).child(s.title))
                .children(s.cards)
        });
        h_flex()
            .id("settings-page")
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .items_start()
            .bg(c.page)
            .text_color(c.fg)
            .child(side)
            .child(
                v_flex()
                    .id("settings-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.settings_scroll)
                    .pt_6()
                    .pl_3()
                    .pr(px(24.))
                    .pb_6()
                    .children(groups)
                    .children(empty),
            )
    }
}

fn section_icon(id: &str) -> &'static str {
    match id {
        "general" => "icons/settings.svg",
        "appearance" => "icons/palette.svg",
        "files" => "icons/folder.svg",
        "quickdraw" => "icons/zap.svg",
        "peek" => "icons/scan-eye.svg",
        "collections" => "icons/layers.svg",
        "about" => "icons/info.svg",
        _ => "icons/app-window.svg",
    }
}
