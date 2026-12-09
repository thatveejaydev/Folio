//! The pane workspace inside an Explorer window: focusing panes, docking dragged tabs,
//! splits, presets, maximize and the pane menu. The arrangement itself (and its rules) is
//! `crate::panes::Layout`; this keeps the window's per-pane widgets and focus in step with it.

use super::*;

/// List and tab-strip state of one pane. The focused pane's lives in the Explorer's own
/// fields (which all list code reads); the other panes' are kept here and swapped in while
/// they're drawn (`Explorer::in_pane`) or when they get focus (`Explorer::sync_focus`).
pub(super) struct PaneUi {
    list_bounds: Rc<Cell<Bounds<Pixels>>>,
    name_end: f32,
    name_start: f32,
    focus_visible: bool,
    tab_scroll: ScrollHandle,
}

impl Default for PaneUi {
    fn default() -> Self {
        Self { list_bounds: Rc::new(Cell::new(Bounds::default())), name_end: 400., name_start: 16., focus_visible: false, tab_scroll: ScrollHandle::new() }
    }
}

/// Where a pane was drawn (window coordinates).
#[derive(Clone, Copy, Default, Debug)]
pub struct PaneGeom {
    /// Below the tab strip: address row, files and status (the docking area).
    pub body: Bounds<Pixels>,
    /// The pane's tab strip (in a single pane: the title bar's tabs).
    pub strip: Bounds<Pixels>,
}

/// Where a tab being dragged inside the window would go.
#[derive(Clone, Debug, PartialEq)]
pub struct DockHint {
    pub pane: u64,
    pub zone: Zone,
    /// Ctrl is held: a copy goes there and the tab stays.
    pub copy: bool,
    /// Dropping there isn't possible, and why.
    pub blocked: Option<&'static str>,
    /// Dropping there leaves everything as it is (the tab back on its own place).
    pub noop: bool,
}

impl DockHint {
    /// The preview's label, e.g. "Move tab · Split right".
    pub fn label(&self) -> String {
        if let Some(reason) = self.blocked {
            return reason.to_string();
        }
        format!("{} tab · {}", if self.copy { "Duplicate" } else { "Move" }, self.zone.action())
    }
}

impl Explorer {
    /// Index in `tabs` of the tab with id `id`.
    pub fn tab_ix(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Indices in `tabs` of pane `pane`'s tabs, in strip order.
    pub fn pane_tab_ixs(&self, pane: u64) -> Vec<usize> {
        self.layout.pane(pane).map(|p| p.tabs.iter().filter_map(|&id| self.tab_ix(id)).collect()).unwrap_or_default()
    }

    /// Index of the tab pane `pane` shows.
    pub fn pane_active_ix(&self, pane: u64) -> Option<usize> {
        self.layout.pane(pane).and_then(|p| self.tab_ix(p.active))
    }

    /// The tab strip scroll handle of `pane`.
    pub fn strip_scroll(&self, pane: u64) -> &ScrollHandle {
        if pane == self.layout.focused {
            &self.tab_scroll
        } else {
            self.pane_ui.get(&pane).map(|u| &u.tab_scroll).unwrap_or(&self.tab_scroll)
        }
    }

    fn exchange_ui(&mut self, ui: PaneUi) -> PaneUi {
        PaneUi {
            list_bounds: std::mem::replace(&mut self.list_bounds, ui.list_bounds),
            name_end: self.name_end.replace(ui.name_end),
            name_start: self.name_start.replace(ui.name_start),
            focus_visible: self.list_focus_visible.replace(ui.focus_visible),
            tab_scroll: std::mem::replace(&mut self.tab_scroll, ui.tab_scroll),
        }
    }

    /// Runs `f` as if pane `pane` were focused: `active` is its tab and the list/strip state is
    /// its own, so the usual drawing code draws it. Used while drawing panes that aren't
    /// focused (and by their virtual lists, which draw rows later).
    pub fn in_pane<R>(&mut self, pane: u64, f: impl FnOnce(&mut Self) -> R) -> R {
        if pane == self.layout.focused || self.drawing_unfocused {
            return f(self);
        }
        let Some(ix) = self.pane_active_ix(pane) else { return f(self) };
        let saved_active = std::mem::replace(&mut self.active, ix);
        let ui = self.pane_ui.remove(&pane).unwrap_or_default();
        let mine = self.exchange_ui(ui);
        let memo = self.selection_memo.borrow_mut().take();
        self.drawing_unfocused = true;
        let r = f(self);
        self.drawing_unfocused = false;
        *self.selection_memo.borrow_mut() = memo;
        let theirs = self.exchange_ui(mine);
        self.pane_ui.insert(pane, theirs);
        self.active = saved_active;
        r
    }

    /// Brings `active` and the swapped-in pane state in line with the layout after it changed
    /// (focus moved from `prev`, panes closed). Ends editing in the pane that lost focus.
    pub(super) fn sync_focus(&mut self, prev: u64, window: &mut Window, cx: &mut Context<Self>) {
        let gone: Vec<u64> = self.pane_ui.keys().copied().filter(|p| self.layout.pane(*p).is_none()).collect();
        for p in gone {
            self.pane_ui.remove(&p);
        }
        self.pane_geom.borrow_mut().retain(|p, _| self.layout.pane(*p).is_some());
        let now = self.layout.focused;
        if let Some(ix) = self.pane_active_ix(now) {
            self.active = ix;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        if now == prev {
            return;
        }
        let incoming = self.pane_ui.remove(&now).unwrap_or_default();
        let outgoing = self.exchange_ui(incoming);
        if self.layout.pane(prev).is_some() {
            self.pane_ui.insert(prev, outgoing);
        }
        self.renaming = None;
        self.editing_path = false;
        self.completions.clear();
        self.search_open = false;
        self.marquee = None;
        let filter = self.tab().filter.clone();
        self.set_filter_text(&filter, window, cx);
        self.reset_selection_memo();
    }

    /// Makes `pane` the one commands act on (a press anywhere in it does this first).
    pub fn focus_pane(&mut self, pane: u64, window: &mut Window, cx: &mut Context<Self>) {
        if pane == self.layout.focused || self.layout.pane(pane).is_none() {
            return;
        }
        // Like clicking elsewhere in one pane: an open rename is committed (in its own pane).
        if self.renaming.is_some() && !self.commit_rename(window, cx) {
            let err = self.renaming.take().and_then(|r| r.error).unwrap_or_default();
            self.announce(format!("Rename cancelled: {err}"));
        }
        let prev = self.layout.focused;
        self.layout.focus(pane);
        self.sync_focus(prev, window, cx);
        self.save_session(cx);
        cx.notify();
    }

    /// Focuses `pane` and its file list, announcing it (keyboard pane switching).
    fn focus_pane_keyboard(&mut self, pane: u64, window: &mut Window, cx: &mut Context<Self>) {
        let prev = self.layout.focused;
        self.layout.focus(pane);
        if self.layout.maximized.is_some_and(|m| m != pane) {
            self.layout.maximized = None;
        }
        self.sync_focus(prev, window, cx);
        window.focus(&self.list_focus, cx);
        let n = self.layout.number(pane);
        let text = format!("Pane {n} of {}: {}", self.layout.count(), self.tab().location.title());
        self.announce(text);
        self.save_session(cx);
        cx.notify();
    }

    pub(super) fn scroll_strip_to_active(&mut self) {
        let pane = self.layout.focused_pane();
        if let Some(pos) = pane.position(pane.active) {
            self.tab_scroll.scroll_to_item(pos);
        }
    }

    /// The pane strip under `p` (window coordinates) and the strip position a tab dropped
    /// there would take: before the first tab whose middle is right of the pointer.
    pub fn strip_target(&self, p: Point<Pixels>) -> Option<(u64, usize)> {
        let geom = self.pane_geom.borrow();
        let single = self.layout.count() == 1;
        let pane = self.layout.leaves().into_iter().filter(|id| self.layout.is_visible(*id)).find(|id| {
            geom.get(id).is_some_and(|g| {
                if single {
                    // The title bar row: anywhere in its height counts, as before panes.
                    p.y >= px(0.) && p.y < px(48.)
                } else {
                    g.strip.contains(&p)
                }
            })
        });
        let pane = pane.or_else(|| (single && p.y >= px(0.) && p.y < px(48.)).then_some(self.layout.focused))?;
        let len = self.layout.pane(pane)?.tabs.len();
        let scroll = self.strip_scroll(pane);
        let at = (0..len).find(|&i| scroll.bounds_for_item(i).is_some_and(|b| p.x < b.origin.x + b.size.width / 2.)).unwrap_or(len);
        Some((pane, at))
    }

    /// Works out where the tab being dragged would go with the pointer at `p` (window
    /// coordinates; `None`: outside the window) and Ctrl `copy`, for the live preview.
    pub fn update_dock_hint(&mut self, p: Option<Point<Pixels>>, copy: bool, cx: &mut Context<Self>) {
        self.dock_pointer = p;
        let hint = p.and_then(|p| self.dock_hint_at(p, copy));
        if hint != self.dock_hint {
            self.dock_hint = hint;
            cx.notify();
        }
    }

    /// Ctrl pressed or released while a tab is dragged: the preview switches between move
    /// and copy without waiting for the pointer to move.
    pub fn dock_modifiers_changed(&mut self, ctrl: bool, cx: &mut Context<Self>) {
        if self.tab_drag.is_some() && cx.has_active_drag() && self.dock_pointer.is_some() {
            self.update_dock_hint(self.dock_pointer, ctrl, cx);
        }
    }

    fn dock_hint_at(&self, p: Point<Pixels>, copy: bool) -> Option<DockHint> {
        let tab = self.tab_drag?;
        let src = self.layout.pane_of(tab)?;
        let (pane, zone) = match self.strip_target(p) {
            Some((pane, at)) => (pane, Zone::Strip(at)),
            None => {
                let geom = self.pane_geom.borrow();
                let (pane, g) = self.layout.leaves().into_iter().filter(|id| self.layout.is_visible(*id)).find_map(|id| {
                    let g = *geom.get(&id)?;
                    g.body.contains(&p).then_some((id, g))
                })?;
                let b = g.body;
                let x = f32::from(p.x - b.origin.x) / f32::from(b.size.width).max(1.);
                let y = f32::from(p.y - b.origin.y) / f32::from(b.size.height).max(1.);
                (pane, Zone::at(x, y))
            }
        };
        let noop = self.layout.is_noop(tab, src, pane, zone, copy);
        // Back over its own pane's middle (no Ctrl): nothing to show, like the prototype.
        if noop && zone == Zone::Center {
            return None;
        }
        let blocked = self.layout.can_dock(src, pane, zone, copy).err();
        Some(DockHint { pane, zone, copy, blocked, noop })
    }

    /// A tab drag of this window ended with a place marked: moves (or, with Ctrl, copies)
    /// the tab there.
    pub fn commit_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hint) = self.dock_hint.take() else { return };
        self.dock_pointer = None;
        cx.notify();
        let Some(tab) = self.tab_drag else { return };
        if let Some(reason) = hint.blocked {
            self.announce(reason);
            return;
        }
        if hint.noop {
            return;
        }
        if std::env::var_os("FOLIO_DEBUG").is_some() {
            eprintln!("tab dock: tab {tab} to pane {} {:?} copy {}", hint.pane, hint.zone, hint.copy);
        }
        self.dock_tab(tab, hint.pane, hint.zone, hint.copy, window, cx);
    }

    /// Puts tab `tab` (or, `copy`, a duplicate of it with its own history, filter, selection
    /// and scroll) on pane `dst` at `zone`.
    pub fn dock_tab(&mut self, tab: u64, dst: u64, zone: Zone, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.layout.pane_of(tab) else { return };
        if let Err(reason) = self.layout.can_dock(src, dst, zone, copy) {
            self.announce(reason);
            return;
        }
        if self.layout.is_noop(tab, src, dst, zone, copy) {
            return;
        }
        let Some(ix) = self.tab_ix(tab) else { return };
        let placed = if copy {
            let snapshot = self.snapshot_tab(&self.tabs[ix]);
            let new = self.create_tab(snapshot, cx);
            self.tabs[new].id
        } else {
            tab
        };
        let prev = self.layout.focused;
        let title = self.tabs[ix].location.title();
        match self.layout.dock(placed, (!copy).then_some(src), dst, zone) {
            Ok(pane) => {
                self.sync_focus(prev, window, cx);
                self.scroll_strip_to_active();
                self.sync_watches();
                let what = if copy { "Duplicated" } else { "Moved" };
                let text = match zone {
                    Zone::Strip(_) if src == dst && !copy => format!("Moved {title} to position {}", self.layout.focused_pane().position(placed).unwrap_or(0) + 1),
                    z if z.is_edge() => format!("{what} {title} to a new pane ({}), pane {} of {}", z.action().to_lowercase(), self.layout.number(pane), self.layout.count()),
                    _ => format!("{what} {title} to pane {} of {}", self.layout.number(pane), self.layout.count()),
                };
                self.announce(text);
            }
            Err(reason) => {
                if copy && let Some(i) = self.tab_ix(placed) {
                    self.tabs.remove(i).cancel.store(true, Ordering::Relaxed);
                    self.sync_focus(prev, window, cx);
                }
                self.announce(reason);
            }
        }
        window.focus(&self.list_focus, cx);
        self.save_session(cx);
        cx.notify();
    }

    /// Single, side by side or four panes, keeping every tab (see `Layout::preset`).
    pub fn apply_preset(&mut self, count: usize, window: &mut Window, cx: &mut Context<Self>) {
        let need = self.layout.preset_needs(count);
        let mut fill = Vec::new();
        for _ in 0..need {
            let snapshot = self.snapshot_tab(self.tab());
            let ix = self.create_tab(snapshot, cx);
            fill.push(self.tabs[ix].id);
        }
        let prev = self.layout.focused;
        self.layout.preset(count, fill);
        self.sync_focus(prev, window, cx);
        self.sync_watches();
        self.split_drag = None;
        self.announce(match self.layout.count() {
            1 => "One pane".to_string(),
            n => format!("{n} panes"),
        });
        window.focus(&self.list_focus, cx);
        self.save_session(cx);
        cx.notify();
    }

    /// Opens a copy of the shown tab in a new pane beside (`Zone::Right`) or below the focused one.
    pub fn split_focused(&mut self, zone: Zone, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tab().id;
        let pane = self.layout.focused;
        self.dock_tab(tab, pane, zone, true, window, cx);
    }

    /// Moves the shown tab to the next (or previous) pane, closing its pane if it was its last.
    pub fn move_tab_to_neighbour(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout.count() < 2 {
            self.announce("Only one pane is open");
            return;
        }
        let to = self.layout.cycle(forward);
        let tab = self.tab().id;
        self.dock_tab(tab, to, Zone::Center, false, window, cx);
    }

    pub fn toggle_maximize(&mut self, pane: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout.count() < 2 {
            return;
        }
        let prev = self.layout.focused;
        self.layout.toggle_maximize(pane);
        self.sync_focus(prev, window, cx);
        self.announce(if self.layout.maximized.is_some() { "Pane maximized. Ctrl+Shift+M restores the other panes." } else { "Panes restored" });
        cx.notify();
    }

    /// Which way splitter `split` divides its space.
    pub fn split_axis(&self, split: u64) -> Option<panes::Axis> {
        fn find(n: &panes::Node, split: u64) -> Option<panes::Axis> {
            match n {
                panes::Node::Leaf(_) => None,
                panes::Node::Split { id, axis, a, b, .. } => {
                    if *id == split { Some(*axis) } else { find(a, split).or_else(|| find(b, split)) }
                }
            }
        }
        find(&self.layout.root, split)
    }

    /// Sets splitter `split` from a drag (`ratio`: where the pointer is across the split).
    pub fn resize_split(&mut self, split: u64, ratio: f32, cx: &mut Context<Self>) {
        if self.layout.resize(split, ratio).is_some() {
            cx.notify();
        }
    }

    /// Arrow keys on a focused splitter move it by 5%.
    pub fn nudge_split(&mut self, split: u64, delta: f32, cx: &mut Context<Self>) {
        if let Some(r) = self.layout.ratio(split)
            && let Some(r) = self.layout.resize(split, r + delta)
        {
            self.announce(format!("{}%", (r * 100.).round()));
            self.save_session(cx);
            cx.notify();
        }
    }

    pub fn end_split_drag(&mut self, cx: &mut Context<Self>) {
        if self.split_drag.take().is_some() {
            self.save_session(cx);
            cx.notify();
        }
    }

    /// The ⋯ menu of pane `pane` (also Alt+Shift+M): splits, moving the shown tab to
    /// another pane, maximize and the layout presets.
    pub fn pane_menu(&self, pane: u64) -> Vec<MenuItem> {
        let count = self.layout.count();
        let can = |zone| self.layout.can_dock(pane, pane, zone, true).is_ok();
        let mut items = vec![
            item("Split right", move |this: &mut Explorer, w, cx| {
                this.focus_pane(pane, w, cx);
                this.split_focused(Zone::Right, w, cx)
            })
            .icon("icons/panel-right.svg")
            .key("Ctrl+\\")
            .enabled(can(Zone::Right)),
            item("Split below", move |this: &mut Explorer, w, cx| {
                this.focus_pane(pane, w, cx);
                this.split_focused(Zone::Bottom, w, cx)
            })
            .icon("icons/panel-bottom.svg")
            .key("Ctrl+Shift+\\")
            .enabled(can(Zone::Bottom)),
        ];
        let others: Vec<u64> = self.layout.leaves().into_iter().filter(|&p| p != pane).collect();
        if !others.is_empty() {
            items.push(MenuItem::Separator);
            for to in others {
                let title = self.pane_active_ix(to).map(|ix| self.tabs[ix].location.title()).unwrap_or_default();
                let label = format!("Move tab to pane {} ({title})", self.layout.number(to));
                items.push(item(label, move |this: &mut Explorer, w, cx| {
                    let Some(tab) = this.layout.pane(pane).map(|p| p.active) else { return };
                    this.dock_tab(tab, to, Zone::Center, false, w, cx)
                }));
            }
        }
        items.push(MenuItem::Separator);
        let maximized = self.layout.maximized == Some(pane);
        items.push(
            item(if maximized { "Restore panes" } else { "Maximize pane" }, move |this: &mut Explorer, w, cx| this.toggle_maximize(pane, w, cx))
                .icon(if maximized { "icons/minimize-2.svg" } else { "icons/maximize-2.svg" })
                .key("Ctrl+Shift+M")
                .enabled(count > 1),
        );
        items.push(MenuItem::Separator);
        items.extend(self.layout_items());
        items
    }

    /// Single / Side by side / Four panes (View menu, pane menu, single-pane layout button).
    pub fn layout_items(&self) -> Vec<MenuItem> {
        let count = self.layout.count();
        vec![
            item("Single pane", |this: &mut Explorer, w, cx| this.apply_preset(1, w, cx)).icon("icons/square.svg").checked(count == 1),
            item("Side by side", |this: &mut Explorer, w, cx| this.apply_preset(2, w, cx)).icon("icons/columns-2.svg").checked(count == 2),
            item("Four panes", |this: &mut Explorer, w, cx| this.apply_preset(4, w, cx)).icon("icons/grid-2x2.svg").checked(count == 4),
        ]
    }

    // ---- actions ----------------------------------------------------------------------------

    pub fn next_split_pane(&mut self, _: &NextSplitPane, window: &mut Window, cx: &mut Context<Self>) {
        let to = self.layout.cycle(true);
        self.focus_pane_keyboard(to, window, cx);
    }

    pub fn prev_split_pane(&mut self, _: &PrevSplitPane, window: &mut Window, cx: &mut Context<Self>) {
        let to = self.layout.cycle(false);
        self.focus_pane_keyboard(to, window, cx);
    }

    pub fn split_right(&mut self, _: &SplitRight, window: &mut Window, cx: &mut Context<Self>) {
        self.split_focused(Zone::Right, window, cx);
    }

    pub fn split_down(&mut self, _: &SplitDown, window: &mut Window, cx: &mut Context<Self>) {
        self.split_focused(Zone::Bottom, window, cx);
    }

    pub fn toggle_maximize_pane(&mut self, _: &ToggleMaximizePane, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.focused;
        self.toggle_maximize(pane, window, cx);
    }

    pub fn move_tab_to_next_pane(&mut self, _: &MoveTabToNextPane, window: &mut Window, cx: &mut Context<Self>) {
        self.move_tab_to_neighbour(true, window, cx);
    }

    pub fn move_tab_to_prev_pane(&mut self, _: &MoveTabToPrevPane, window: &mut Window, cx: &mut Context<Self>) {
        self.move_tab_to_neighbour(false, window, cx);
    }

    fn shift_tab(&mut self, right: bool, cx: &mut Context<Self>) {
        let pane = self.layout.focused;
        let p = self.layout.focused_pane();
        let Some(i) = p.position(self.tab().id) else { return };
        let to = if right { i + 1 } else { i.wrapping_sub(1) };
        if to < p.tabs.len() {
            self.move_tab(pane, i, to, cx);
            self.scroll_strip_to_active();
        }
    }

    pub fn move_tab_left(&mut self, _: &MoveTabLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.shift_tab(false, cx);
    }

    pub fn move_tab_right(&mut self, _: &MoveTabRight, _: &mut Window, cx: &mut Context<Self>) {
        self.shift_tab(true, cx);
    }

    pub fn layout_single(&mut self, _: &LayoutSingle, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_preset(1, window, cx);
    }

    pub fn layout_side_by_side(&mut self, _: &LayoutSideBySide, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_preset(2, window, cx);
    }

    pub fn layout_four_panes(&mut self, _: &LayoutFourPanes, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_preset(4, window, cx);
    }

    pub fn pane_menu_key(&mut self, _: &PaneMenu, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.focused;
        let at = self.pane_geom.borrow().get(&pane).map(|g| g.body.origin + point(px(24.), px(8.))).unwrap_or(self.cursor_menu_position());
        let items = self.pane_menu(pane);
        self.open_menu("Pane", at, items, window, cx);
    }
}
