//! The pane workspace of an Explorer window: up to four panes side by side or stacked,
//! each with its own tab strip. Panes refer to tabs by id only (the tabs themselves, with
//! their listings, history and selection, stay in `Explorer::tabs`), so moving a tab between
//! panes never reloads it and async replies keyed by tab id keep reaching it.
//!
//! Pure data and rules, no GPUI: the tree, docking, presets, pruning and session form.

use serde::{Deserialize, Serialize};

/// Most panes a window shows at once.
pub const MAX_PANES: usize = 4;
/// Limits for a splitter (fraction of the split given to its first side).
pub const MIN_RATIO: f32 = 0.25;
pub const MAX_RATIO: f32 = 0.75;

/// How a split lays out its two sides.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Axis {
    /// Side by side (first on the left).
    Row,
    /// Stacked (first on top).
    Column,
}

/// Where a dragged tab is dropped on a pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Zone {
    /// The pane's tab strip, before tab `at` of that pane (its length: at the end).
    Strip(usize),
    /// The middle of the pane: added as its last tab.
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

impl Zone {
    pub fn is_edge(self) -> bool {
        matches!(self, Zone::Left | Zone::Right | Zone::Top | Zone::Bottom)
    }

    /// What dropping there does, for the drop preview.
    pub fn action(self) -> &'static str {
        match self {
            Zone::Strip(_) => "Insert here",
            Zone::Center => "Add to this pane",
            Zone::Left => "Split left",
            Zone::Right => "Split right",
            Zone::Top => "Split above",
            Zone::Bottom => "Split below",
        }
    }

    /// The zone for a pointer at fractions `x`, `y` (0..1) of a pane's body: the nearest edge
    /// when within a quarter of it, else the middle.
    pub fn at(x: f32, y: f32) -> Zone {
        let mut d = [(Zone::Left, x), (Zone::Right, 1. - x), (Zone::Top, y), (Zone::Bottom, 1. - y)];
        d.sort_by(|a, b| a.1.total_cmp(&b.1));
        if d[0].1 < 0.25 { d[0].0 } else { Zone::Center }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Leaf(u64),
    Split { id: u64, axis: Axis, ratio: f32, a: Box<Node>, b: Box<Node> },
}

impl Node {
    fn leaves(&self, out: &mut Vec<u64>) {
        match self {
            Node::Leaf(p) => out.push(*p),
            Node::Split { a, b, .. } => {
                a.leaves(out);
                b.leaves(out);
            }
        }
    }

    /// Drops leaves not in `keep`, collapsing splits left with one side.
    fn prune(self, keep: &dyn Fn(u64) -> bool) -> Option<Node> {
        match self {
            Node::Leaf(p) => keep(p).then_some(Node::Leaf(p)),
            Node::Split { id, axis, ratio, a, b } => match (a.prune(keep), b.prune(keep)) {
                (Some(a), Some(b)) => Some(Node::Split { id, axis, ratio, a: Box::new(a), b: Box::new(b) }),
                (one, None) | (None, one) => one,
            },
        }
    }

    /// Replaces leaf `pane` with `with`.
    fn replace_leaf(self, pane: u64, with: &mut Option<Node>) -> Node {
        match self {
            Node::Leaf(p) if p == pane => with.take().unwrap_or(Node::Leaf(p)),
            Node::Leaf(p) => Node::Leaf(p),
            Node::Split { id, axis, ratio, a, b } => {
                let a = a.replace_leaf(pane, with);
                let b = b.replace_leaf(pane, with);
                Node::Split { id, axis, ratio, a: Box::new(a), b: Box::new(b) }
            }
        }
    }

    fn split_mut(&mut self, split: u64) -> Option<&mut f32> {
        match self {
            Node::Leaf(_) => None,
            Node::Split { id, ratio, a, b, .. } => {
                if *id == split {
                    Some(ratio)
                } else {
                    a.split_mut(split).or_else(|| b.split_mut(split))
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pane {
    pub id: u64,
    /// Tab ids in strip order.
    pub tabs: Vec<u64>,
    /// The tab shown (always one of `tabs` when there are any).
    pub active: u64,
}

impl Pane {
    pub fn position(&self, tab: u64) -> Option<usize> {
        self.tabs.iter().position(|&t| t == tab)
    }
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub root: Node,
    pub panes: Vec<Pane>,
    /// The pane keyboard, sidebar and toolbar commands act on.
    pub focused: u64,
    /// A pane shown alone (the others keep their tabs), until restored.
    pub maximized: Option<u64>,
    next_id: u64,
}

/// Why a dock can't happen, for the drop preview.
pub const NEED_COPY: &str = "Hold Ctrl to split a copy of this pane's only tab";
pub const FULL: &str = "Four panes are open · drop in the middle to add the tab";

impl Layout {
    /// One pane holding `tabs` (in order), showing `active`.
    pub fn single(tabs: Vec<u64>, active: u64) -> Self {
        let active = if tabs.contains(&active) { active } else { tabs.first().copied().unwrap_or(0) };
        Layout { root: Node::Leaf(1), panes: vec![Pane { id: 1, tabs, active }], focused: 1, maximized: None, next_id: 2 }
    }

    fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Pane ids in reading order (left to right, top to bottom within splits).
    pub fn leaves(&self) -> Vec<u64> {
        let mut v = Vec::new();
        self.root.leaves(&mut v);
        v
    }

    pub fn count(&self) -> usize {
        self.panes.len()
    }

    pub fn pane(&self, id: u64) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_mut(&mut self, id: u64) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn focused_pane(&self) -> &Pane {
        self.pane(self.focused).unwrap_or(&self.panes[0])
    }

    /// The pane holding tab `tab`.
    pub fn pane_of(&self, tab: u64) -> Option<u64> {
        self.panes.iter().find(|p| p.tabs.contains(&tab)).map(|p| p.id)
    }

    /// 1-based position of a pane in reading order.
    pub fn number(&self, pane: u64) -> usize {
        self.leaves().iter().position(|&p| p == pane).map_or(0, |i| i + 1)
    }

    /// Every tab in reading order (pane by pane, strip order within each).
    pub fn ordered_tabs(&self) -> Vec<u64> {
        self.leaves().into_iter().filter_map(|p| self.pane(p)).flat_map(|p| p.tabs.clone()).collect()
    }

    /// The node to draw: the maximized pane alone, else the whole tree.
    pub fn visible_root(&self) -> Node {
        match self.maximized.filter(|m| self.pane(*m).is_some() && self.count() > 1) {
            Some(m) => Node::Leaf(m),
            None => self.root.clone(),
        }
    }

    /// Whether `pane` is drawn (not hidden behind another pane's maximize).
    pub fn is_visible(&self, pane: u64) -> bool {
        self.maximized.is_none_or(|m| m == pane || self.pane(m).is_none())
    }

    pub fn focus(&mut self, pane: u64) {
        if self.pane(pane).is_some() {
            self.focused = pane;
            if !self.is_visible(pane) {
                self.maximized = None;
            }
        }
    }

    /// Shows tab `tab` in its pane and focuses that pane.
    pub fn activate(&mut self, tab: u64) {
        if let Some(pid) = self.pane_of(tab) {
            if let Some(p) = self.pane_mut(pid) {
                p.active = tab;
            }
            self.focus(pid);
        }
    }

    /// Adds `tab` to `pane` at strip position `at` (end when `None` or past it) and shows it.
    pub fn insert(&mut self, pane: u64, tab: u64, at: Option<usize>) {
        let pid = if self.pane(pane).is_some() { pane } else { self.focused };
        let Some(p) = self.pane_mut(pid).or_else(|| None) else { return };
        let at = at.unwrap_or(p.tabs.len()).min(p.tabs.len());
        p.tabs.insert(at, tab);
        p.active = tab;
    }

    /// Takes tab `tab` out of its pane. The pane shows its neighbour instead; a pane left
    /// empty is closed (unless it's the only one) and focus moves to the pane in its place.
    /// Returns the pane it was in.
    pub fn remove(&mut self, tab: u64) -> Option<u64> {
        let pid = self.pane_of(tab)?;
        let p = self.pane_mut(pid)?;
        let i = p.position(tab)?;
        p.tabs.remove(i);
        if p.active == tab {
            p.active = p.tabs.get(i.min(p.tabs.len().saturating_sub(1))).copied().unwrap_or(0);
        }
        if p.tabs.is_empty() && self.panes.len() > 1 {
            self.close_pane(pid);
        }
        Some(pid)
    }

    /// Removes an (empty) pane from the tree; focus goes to the pane before it in reading
    /// order (else the first).
    fn close_pane(&mut self, pane: u64) {
        let order = self.leaves();
        let ix = order.iter().position(|&p| p == pane).unwrap_or(0);
        self.panes.retain(|p| p.id != pane);
        let root = std::mem::replace(&mut self.root, Node::Leaf(0));
        self.root = root.prune(&|p| p != pane).unwrap_or(Node::Leaf(self.panes[0].id));
        if self.focused == pane {
            let left = self.leaves();
            self.focused = left.get(ix.saturating_sub(1).min(left.len() - 1)).copied().unwrap_or(self.panes[0].id);
        }
        if self.maximized == Some(pane) {
            self.maximized = None;
        }
    }

    /// Moves tab `from` to strip position `to` within its pane.
    pub fn reorder(&mut self, pane: u64, from: usize, to: usize) -> bool {
        let Some(p) = self.pane_mut(pane) else { return false };
        if from >= p.tabs.len() || to >= p.tabs.len() || from == to {
            return false;
        }
        let t = p.tabs.remove(from);
        p.tabs.insert(to, t);
        true
    }

    /// Whether tab `tab` (in pane `src`) may be dropped on `dst` at `zone`; `copy` places a
    /// duplicate and leaves the original where it is.
    pub fn can_dock(&self, src: u64, dst: u64, zone: Zone, copy: bool) -> Result<(), &'static str> {
        if !zone.is_edge() {
            return Ok(());
        }
        let src_len = self.pane(src).map_or(0, |p| p.tabs.len());
        if src == dst && src_len == 1 && !copy {
            return Err(NEED_COPY);
        }
        let freed = usize::from(src != dst && !copy && src_len == 1);
        if self.count() - freed >= MAX_PANES {
            return Err(FULL);
        }
        Ok(())
    }

    /// Whether dropping there changes nothing (the tab back on its own pane, not copied).
    pub fn is_noop(&self, tab: u64, src: u64, dst: u64, zone: Zone, copy: bool) -> bool {
        if copy || src != dst {
            return false;
        }
        match zone {
            Zone::Center => true,
            Zone::Strip(at) => self.pane(src).and_then(|p| p.position(tab)).is_some_and(|i| at == i || at == i + 1),
            _ => false,
        }
    }

    /// Places tab `placed` on `dst` at `zone`. `moved_from` is the pane to take it out of (a
    /// move), `None` for a new copy that isn't in any pane yet. Returns the pane now showing
    /// it, which gets focus. Empty panes left behind close; maximize ends.
    pub fn dock(&mut self, placed: u64, moved_from: Option<u64>, dst: u64, zone: Zone) -> Result<u64, &'static str> {
        let src = moved_from.unwrap_or(dst);
        if self.pane(dst).is_none() {
            return Err("That pane is gone");
        }
        self.can_dock(src, dst, zone, moved_from.is_none())?;
        let target = match zone {
            Zone::Strip(at) => {
                let mut at = at;
                if let Some(from) = moved_from {
                    let p = self.pane_mut(from).ok_or("That pane is gone")?;
                    let i = p.position(placed).ok_or("That tab is gone")?;
                    if from == dst && i < at {
                        at -= 1;
                    }
                    p.tabs.remove(i);
                    if p.active == placed {
                        p.active = p.tabs.get(i.min(p.tabs.len().saturating_sub(1))).copied().unwrap_or(0);
                    }
                }
                self.insert(dst, placed, Some(at));
                dst
            }
            Zone::Center => {
                if let Some(from) = moved_from {
                    self.take_out(from, placed);
                }
                self.insert(dst, placed, None);
                dst
            }
            edge => {
                if let Some(from) = moved_from {
                    self.take_out(from, placed);
                }
                let id = self.fresh_id();
                self.panes.push(Pane { id, tabs: vec![placed], active: placed });
                let axis = if matches!(edge, Zone::Left | Zone::Right) { Axis::Row } else { Axis::Column };
                let first = matches!(edge, Zone::Left | Zone::Top);
                let split = self.fresh_id();
                let (a, b) = if first { (Node::Leaf(id), Node::Leaf(dst)) } else { (Node::Leaf(dst), Node::Leaf(id)) };
                let mut with = Some(Node::Split { id: split, axis, ratio: 0.5, a: Box::new(a), b: Box::new(b) });
                let root = std::mem::replace(&mut self.root, Node::Leaf(0));
                self.root = root.replace_leaf(dst, &mut with);
                id
            }
        };
        // A pane the tab left may now be empty.
        let empty: Vec<u64> = self.panes.iter().filter(|p| p.tabs.is_empty()).map(|p| p.id).collect();
        for e in empty {
            if self.panes.len() > 1 {
                self.close_pane(e);
            }
        }
        self.maximized = None;
        self.focused = target;
        Ok(target)
    }

    /// Takes `tab` out of `pane` without closing the pane (the caller prunes).
    fn take_out(&mut self, pane: u64, tab: u64) {
        if let Some(p) = self.pane_mut(pane)
            && let Some(i) = p.position(tab)
        {
            p.tabs.remove(i);
            if p.active == tab {
                p.active = p.tabs.get(i.min(p.tabs.len().saturating_sub(1))).copied().unwrap_or(0);
            }
        }
    }

    /// How many new tabs `preset(count, ..)` needs (copies for panes that don't exist yet).
    pub fn preset_needs(&self, count: usize) -> usize {
        count.saturating_sub(self.count())
    }

    /// Switches to 1, 2 (side by side) or 4 (a grid) panes, keeping every tab: the focused
    /// pane comes first, then the others in reading order; panes beyond `count` hand their
    /// tabs to the first, and missing panes are filled with `fill` (new tab ids, one each).
    pub fn preset(&mut self, count: usize, fill: Vec<u64>) {
        let count = count.clamp(1, MAX_PANES);
        let mut order = vec![self.focused];
        order.extend(self.leaves().into_iter().filter(|&p| p != self.focused));
        let keep: Vec<u64> = order.iter().copied().take(count).collect();
        let mut moved = Vec::new();
        for p in order.iter().skip(count) {
            if let Some(pane) = self.pane(*p) {
                moved.extend(pane.tabs.clone());
            }
        }
        self.panes.retain(|p| keep.contains(&p.id));
        if let Some(first) = self.pane_mut(keep[0]) {
            first.tabs.extend(moved);
        }
        let mut group = keep;
        for tab in fill {
            if group.len() >= count {
                break;
            }
            let id = self.fresh_id();
            self.panes.push(Pane { id, tabs: vec![tab], active: tab });
            group.push(id);
        }
        let leaf = |i: usize| Node::Leaf(group[i.min(group.len() - 1)]);
        let row = |me: &mut Self, a: Node, b: Node| Node::Split { id: me.fresh_id(), axis: Axis::Row, ratio: 0.5, a: Box::new(a), b: Box::new(b) };
        self.root = match group.len() {
            1 => leaf(0),
            2 => row(self, leaf(0), leaf(1)),
            3 => {
                let bottom = row(self, leaf(1), leaf(2));
                Node::Split { id: self.fresh_id(), axis: Axis::Column, ratio: 0.5, a: Box::new(leaf(0)), b: Box::new(bottom) }
            }
            _ => {
                let top = row(self, leaf(0), leaf(1));
                let bottom = row(self, leaf(2), leaf(3));
                Node::Split { id: self.fresh_id(), axis: Axis::Column, ratio: 0.5, a: Box::new(top), b: Box::new(bottom) }
            }
        };
        self.focused = group[0];
        self.maximized = None;
    }

    /// Sets a splitter (clamped so neither side gets too small). Returns the ratio applied.
    pub fn resize(&mut self, split: u64, ratio: f32) -> Option<f32> {
        let r = self.root.split_mut(split)?;
        *r = ratio.clamp(MIN_RATIO, MAX_RATIO);
        Some(*r)
    }

    pub fn ratio(&self, split: u64) -> Option<f32> {
        fn find(n: &Node, split: u64) -> Option<f32> {
            match n {
                Node::Leaf(_) => None,
                Node::Split { id, ratio, a, b, .. } => {
                    if *id == split { Some(*ratio) } else { find(a, split).or_else(|| find(b, split)) }
                }
            }
        }
        find(&self.root, split)
    }

    /// The pane after (or before) the focused one in reading order, wrapping. Ends maximize,
    /// so the pane reached is visible.
    pub fn cycle(&self, forward: bool) -> u64 {
        let order = self.leaves();
        let i = order.iter().position(|&p| p == self.focused).unwrap_or(0);
        let n = order.len();
        order[if forward { (i + 1) % n } else { (i + n - 1) % n }]
    }

    pub fn toggle_maximize(&mut self, pane: u64) {
        if self.count() < 2 || self.pane(pane).is_none() {
            self.maximized = None;
            return;
        }
        self.maximized = if self.maximized == Some(pane) { None } else { Some(pane) };
        self.focused = pane;
    }

    // ---- session ------------------------------------------------------------------------

    /// The arrangement for the saved session (tabs are saved separately, in `ordered_tabs`
    /// order), or `None` for a lone pane (the old, flat form says it all).
    pub fn to_session(&self) -> Option<SessionLayout> {
        if self.count() < 2 {
            return None;
        }
        fn node(l: &Layout, n: &Node) -> SessionNode {
            match n {
                Node::Leaf(p) => {
                    let pane = l.pane(*p);
                    let tabs = pane.map_or(0, |p| p.tabs.len());
                    let active = pane.and_then(|p| p.position(p.active)).unwrap_or(0);
                    SessionNode::Pane { tabs, active }
                }
                Node::Split { axis, ratio, a, b, .. } => {
                    SessionNode::Split { axis: *axis, ratio: *ratio, a: Box::new(node(l, a)), b: Box::new(node(l, b)) }
                }
            }
        }
        let focused = self.leaves().iter().position(|&p| p == self.focused).unwrap_or(0);
        Some(SessionLayout { root: node(self, &self.root), focused })
    }

    /// Rebuilds a saved arrangement over `tabs` (the session's tabs, in order). `None` when it
    /// doesn't fit them (edited or from another version): the caller shows one pane instead.
    pub fn from_session(tabs: &[u64], s: &SessionLayout) -> Option<Layout> {
        let mut l = Layout { root: Node::Leaf(0), panes: Vec::new(), focused: 0, maximized: None, next_id: 1 };
        let mut next = 0usize;
        fn build(l: &mut Layout, n: &SessionNode, tabs: &[u64], next: &mut usize, depth: usize) -> Option<Node> {
            if depth > MAX_PANES {
                return None;
            }
            match n {
                SessionNode::Pane { tabs: count, active } => {
                    if *count == 0 || *next + count > tabs.len() {
                        return None;
                    }
                    let mine = tabs[*next..*next + count].to_vec();
                    *next += count;
                    let id = l.fresh_id();
                    let active = mine.get(*active).copied().unwrap_or(mine[0]);
                    l.panes.push(Pane { id, tabs: mine, active });
                    Some(Node::Leaf(id))
                }
                SessionNode::Split { axis, ratio, a, b } => {
                    let a = build(l, a, tabs, next, depth + 1)?;
                    let b = build(l, b, tabs, next, depth + 1)?;
                    let ratio = if ratio.is_finite() { ratio.clamp(MIN_RATIO, MAX_RATIO) } else { 0.5 };
                    Some(Node::Split { id: l.fresh_id(), axis: *axis, ratio, a: Box::new(a), b: Box::new(b) })
                }
            }
        }
        l.root = build(&mut l, &s.root, tabs, &mut next, 0)?;
        if next != tabs.len() || l.panes.len() > MAX_PANES || l.panes.len() < 2 {
            return None;
        }
        let order = l.leaves();
        l.focused = order.get(s.focused).copied().unwrap_or(order[0]);
        Some(l)
    }
}

/// A saved pane arrangement. Panes take consecutive tabs from the session's flat tab list
/// (which older versions read on its own, so they still restore every tab).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionLayout {
    pub root: SessionNode,
    /// The focused pane's position in reading order.
    #[serde(default)]
    pub focused: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SessionNode {
    /// `tabs` consecutive session tabs, showing the `active`-th.
    Pane { tabs: usize, active: usize },
    Split { axis: Axis, ratio: f32, a: Box<SessionNode>, b: Box<SessionNode> },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tabs(l: &Layout, pane: u64) -> Vec<u64> {
        l.pane(pane).unwrap().tabs.clone()
    }

    #[test]
    fn zone_picks_nearest_edge_within_a_quarter() {
        assert_eq!(Zone::at(0.5, 0.5), Zone::Center);
        assert_eq!(Zone::at(0.1, 0.5), Zone::Left);
        assert_eq!(Zone::at(0.9, 0.4), Zone::Right);
        assert_eq!(Zone::at(0.5, 0.05), Zone::Top);
        assert_eq!(Zone::at(0.6, 0.95), Zone::Bottom);
        assert_eq!(Zone::at(0.26, 0.74), Zone::Center);
    }

    #[test]
    fn edge_dock_splits_and_moves_the_tab() {
        let mut l = Layout::single(vec![10, 11], 10);
        let new = l.dock(11, Some(1), 1, Zone::Right).unwrap();
        assert_eq!(l.leaves(), vec![1, new]);
        assert_eq!(tabs(&l, 1), vec![10]);
        assert_eq!(tabs(&l, new), vec![11]);
        assert_eq!(l.focused, new);
        assert_eq!(l.pane(1).unwrap().active, 10, "the source pane shows its remaining tab");
        // Left / Top put the new pane first.
        let top = l.dock(10, None, new, Zone::Top).unwrap();
        assert_eq!(l.leaves(), vec![1, top, new]);
        match &l.root {
            Node::Split { axis: Axis::Row, b, .. } => assert!(matches!(**b, Node::Split { axis: Axis::Column, .. })),
            other => panic!("unexpected tree {other:?}"),
        }
    }

    #[test]
    fn single_tab_pane_needs_a_copy_to_split_itself() {
        let mut l = Layout::single(vec![1], 1);
        assert_eq!(l.can_dock(1, 1, Zone::Left, false), Err(NEED_COPY));
        assert!(l.can_dock(1, 1, Zone::Left, true).is_ok());
        let new = l.dock(2, None, 1, Zone::Left).unwrap();
        assert_eq!(l.leaves(), vec![new, 1]);
        assert_eq!(l.ordered_tabs(), vec![2, 1]);
    }

    #[test]
    fn four_panes_is_the_limit_unless_a_pane_frees_up() {
        let mut l = Layout::single(vec![1, 2, 3, 4, 5], 1);
        l.dock(2, Some(1), 1, Zone::Right).unwrap();
        l.dock(3, Some(1), 1, Zone::Bottom).unwrap();
        let p4 = l.dock(4, Some(1), 1, Zone::Bottom).unwrap();
        assert_eq!(l.count(), 4);
        assert_eq!(l.can_dock(1, 1, Zone::Left, false), Err(FULL));
        assert_eq!(l.can_dock(1, 1, Zone::Left, true), Err(FULL));
        assert!(l.can_dock(1, p4, Zone::Center, false).is_ok(), "the middle always works");
        // Moving a pane's only tab to another pane's edge frees its pane first.
        assert!(l.can_dock(p4, 1, Zone::Right, false).is_ok());
        l.dock(4, Some(p4), 1, Zone::Right).unwrap();
        assert_eq!(l.count(), 4);
        assert!(l.pane(p4).is_none(), "the emptied pane closed");
    }

    #[test]
    fn moving_the_last_tab_collapses_its_pane() {
        let mut l = Layout::single(vec![1, 2], 1);
        let p2 = l.dock(2, Some(1), 1, Zone::Right).unwrap();
        l.dock(2, Some(p2), 1, Zone::Center).unwrap();
        assert_eq!(l.count(), 1);
        assert_eq!(l.root, Node::Leaf(1));
        assert_eq!(tabs(&l, 1), vec![1, 2]);
        assert_eq!(l.focused, 1);
        assert_eq!(l.pane(1).unwrap().active, 2);
    }

    #[test]
    fn strip_insert_and_reorder_account_for_the_removed_tab() {
        let mut l = Layout::single(vec![1, 2, 3, 4], 1);
        assert!(l.is_noop(2, 1, 1, Zone::Strip(1), false));
        assert!(l.is_noop(2, 1, 1, Zone::Strip(2), false));
        assert!(l.is_noop(2, 1, 1, Zone::Center, false));
        l.dock(1, Some(1), 1, Zone::Strip(3)).unwrap();
        assert_eq!(tabs(&l, 1), vec![2, 3, 1, 4]);
        l.dock(4, Some(1), 1, Zone::Strip(0)).unwrap();
        assert_eq!(tabs(&l, 1), vec![4, 2, 3, 1]);
        // Into another pane's strip, and a copy that stays put too.
        let p2 = l.dock(1, Some(1), 1, Zone::Right).unwrap();
        l.dock(3, Some(1), p2, Zone::Strip(0)).unwrap();
        assert_eq!(tabs(&l, p2), vec![3, 1]);
        l.dock(99, None, p2, Zone::Strip(1)).unwrap();
        assert_eq!(tabs(&l, p2), vec![3, 99, 1]);
        assert_eq!(tabs(&l, 1), vec![4, 2]);
    }

    #[test]
    fn removing_tabs_picks_a_neighbour_and_closes_empty_panes() {
        let mut l = Layout::single(vec![1, 2, 3], 2);
        l.remove(2);
        assert_eq!(l.pane(1).unwrap().active, 3);
        let p2 = l.dock(3, Some(1), 1, Zone::Bottom).unwrap();
        l.focus(p2);
        l.toggle_maximize(p2);
        assert_eq!(l.visible_root(), Node::Leaf(p2));
        l.remove(3);
        assert_eq!(l.count(), 1);
        assert_eq!(l.focused, 1);
        assert_eq!(l.maximized, None);
        // The only pane stays even when empty (the window owns its last tab).
        l.remove(1);
        assert_eq!(l.count(), 1);
    }

    #[test]
    fn presets_keep_every_tab() {
        let mut l = Layout::single(vec![1, 2, 3], 1);
        assert_eq!(l.preset_needs(4), 3);
        l.preset(4, vec![7, 8, 9]);
        assert_eq!(l.count(), 4);
        assert_eq!(l.ordered_tabs(), vec![1, 2, 3, 7, 8, 9]);
        let order = l.leaves();
        assert_eq!(order[0], 1, "the focused pane stays first");
        // Focus the third pane, go to two: it comes first and the rest merge into it.
        l.focus(order[2]);
        l.preset(2, vec![]);
        assert_eq!(l.count(), 2);
        assert_eq!(l.leaves()[0], order[2]);
        let mut all = l.ordered_tabs();
        all.sort();
        assert_eq!(all, vec![1, 2, 3, 7, 8, 9]);
        l.preset(1, vec![]);
        assert_eq!(l.count(), 1);
        assert_eq!(l.ordered_tabs().len(), 6);
    }

    #[test]
    fn splitters_clamp_and_cycle_wraps() {
        let mut l = Layout::single(vec![1, 2], 1);
        let p2 = l.dock(2, Some(1), 1, Zone::Right).unwrap();
        let Node::Split { id, .. } = l.root else { panic!() };
        assert_eq!(l.resize(id, 0.05), Some(MIN_RATIO));
        assert_eq!(l.resize(id, 0.99), Some(MAX_RATIO));
        assert_eq!(l.resize(id, 0.4), Some(0.4));
        assert_eq!(l.cycle(true), 1);
        l.focus(1);
        assert_eq!(l.cycle(true), p2);
        assert_eq!(l.cycle(false), p2);
    }

    #[test]
    fn session_round_trips_and_rejects_mismatches() {
        let mut l = Layout::single(vec![1, 2, 3, 4], 2);
        let p2 = l.dock(3, Some(1), 1, Zone::Right).unwrap();
        l.dock(4, Some(1), p2, Zone::Bottom).unwrap();
        l.focus(p2);
        let s = l.to_session().unwrap();
        let json = serde_json::to_string(&s).unwrap();
        let back: SessionLayout = serde_json::from_str(&json).unwrap();
        let ids = l.ordered_tabs();
        let r = Layout::from_session(&ids, &back).unwrap();
        assert_eq!(r.ordered_tabs(), ids);
        assert_eq!(r.count(), 3);
        assert_eq!(r.focused_pane().tabs, vec![3]);
        assert_eq!(r.pane(r.leaves()[0]).unwrap().active, 2, "each pane's shown tab is kept");
        // A layout that doesn't cover the tabs exactly (other version, edited file) is ignored.
        assert!(Layout::from_session(&ids[..3], &back).is_none());
        assert!(Layout::from_session(&[ids.clone(), vec![9]].concat(), &back).is_none());
        assert!(Layout::single(vec![1], 1).to_session().is_none(), "one pane saves no layout");
    }
}
