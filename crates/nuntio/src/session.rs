//! The tabs of a window, the panes of each tab and the focus, kept
//! consistent: a tab's split tree has exactly its panes as leaves, and its
//! focused pane is one of them. Every operation reports what it changed
//! (`Change`), which the window turns into effects in one place
//! (`WindowState::apply`). Generic over the pane, so it is tested without
//! terminals.

use nuntio_render::Rect;

use crate::event::PaneId;
use crate::pane_tree::{Axis, Direction, Divider, Layout, PaneTree};
use crate::tabs::{Placement, Tab, Tabs};

/// A pane as the session sees it.
pub trait Leaf {
    fn id(&self) -> PaneId;
}

/// The panes of one tab and how they are split.
pub struct TabContent<P> {
    tree: PaneTree,
    panes: Vec<P>,
    focused: PaneId,
}

impl<P: Leaf> TabContent<P> {
    fn new(first: P) -> Self {
        Self {
            tree: PaneTree::new(first.id()),
            focused: first.id(),
            panes: vec![first],
        }
    }

    pub fn focused(&self) -> PaneId {
        self.focused
    }

    pub fn panes(&self) -> &[P] {
        &self.panes
    }

    pub fn panes_mut(&mut self) -> &mut [P] {
        &mut self.panes
    }

    pub fn pane(&self, id: PaneId) -> Option<&P> {
        self.panes.iter().find(|p| p.id() == id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut P> {
        self.panes.iter_mut().find(|p| p.id() == id)
    }

    pub fn focused_pane(&self) -> &P {
        self.pane(self.focused).expect("focused pane exists")
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.pane(id).is_some()
    }

    /// Where the panes and dividers go in `area`.
    pub fn layout(&self, area: Rect, gap: f32) -> Layout {
        self.tree.layout(area, gap)
    }
}

/// What a session operation changed; `WindowState::apply` turns it into
/// effects.
pub struct Change<P> {
    /// The previously focused pane, if the focus moved and it still exists.
    pub focus_out: Option<PaneId>,
    /// The newly focused pane of the active tab, if the focus moved.
    pub focus_in: Option<PaneId>,
    pub active_tab_changed: bool,
    /// Tabs were opened or closed: tab indices shift.
    pub tab_set_changed: bool,
    pub tabs_reordered: bool,
    /// Panes were added or removed, or zoom was toggled.
    pub panes_changed: bool,
    /// The terminals must be fit to their areas again.
    pub relayout: bool,
    /// The panes that were closed; dropping them ends their shells.
    pub closed: Vec<P>,
}

impl<P> Default for Change<P> {
    fn default() -> Self {
        Self {
            focus_out: None,
            focus_in: None,
            active_tab_changed: false,
            tab_set_changed: false,
            tabs_reordered: false,
            panes_changed: false,
            relayout: false,
            closed: Vec::new(),
        }
    }
}

impl<P> Change<P> {
    pub fn is_empty(&self) -> bool {
        self.focus_out.is_none()
            && self.focus_in.is_none()
            && !self.active_tab_changed
            && !self.tab_set_changed
            && !self.tabs_reordered
            && !self.panes_changed
            && !self.relayout
            && self.closed.is_empty()
    }
}

/// How closing a pane or a tab went.
pub enum Closed<P> {
    /// No such pane or tab.
    Unknown,
    /// It is the last tab, which stays: the caller quits.
    LastTab,
    Done(Change<P>),
}

pub struct Session<P> {
    tabs: Tabs<TabContent<P>>,
}

impl<P: Leaf> Session<P> {
    pub fn new(first: P) -> Self {
        Self {
            tabs: Tabs::new(TabContent::new(first)),
        }
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn active_index(&self) -> usize {
        self.tabs.active_index()
    }

    pub fn active(&self) -> &Tab<TabContent<P>> {
        self.tabs.active()
    }

    pub fn active_mut(&mut self) -> &mut Tab<TabContent<P>> {
        self.tabs.active_mut()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Tab<TabContent<P>>> {
        self.tabs.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tab<TabContent<P>>> {
        self.tabs.iter_mut()
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Tab<TabContent<P>>> {
        self.tabs.get_mut(index)
    }

    pub fn position(&self, predicate: impl FnMut(&TabContent<P>) -> bool) -> Option<usize> {
        self.tabs.position(predicate)
    }

    /// Open a tab with `pane` at `placement`; it becomes active.
    pub fn open_tab(&mut self, pane: P, placement: Placement) -> Change<P> {
        let before = self.focused();
        self.tabs.open(TabContent::new(pane), placement);
        self.settle(
            before,
            Change {
                active_tab_changed: true,
                tab_set_changed: true,
                panes_changed: true,
                relayout: true,
                ..Change::default()
            },
        )
    }

    /// Split the focused pane, putting `pane` right of or below it, and
    /// focus `pane`.
    pub fn split(&mut self, pane: P, axis: Axis) -> Change<P> {
        let before = self.focused();
        let content = &mut self.tabs.active_mut().content;
        let new = pane.id();
        assert!(
            content.tree.split(content.focused, new, axis),
            "focused pane is in the tree"
        );
        content.panes.push(pane);
        content.focused = new;
        self.settle(
            before,
            Change {
                panes_changed: true,
                relayout: true,
                ..Change::default()
            },
        )
    }

    /// Close the pane `id` in whatever tab it is; a tab's last pane closes
    /// the tab. A closed focused pane passes the focus to its sibling.
    pub fn close_pane(&mut self, id: PaneId) -> Closed<P> {
        let Some(index) = self.tabs.position(|c| c.contains(id)) else {
            return Closed::Unknown;
        };
        let before = self.focused();
        let content = &mut self.tabs.get_mut(index).expect("found above").content;
        let Some(next) = content.tree.remove(id) else {
            return self.close_tab(index);
        };
        let at = content
            .panes
            .iter()
            .position(|p| p.id() == id)
            .expect("found above");
        let closed = content.panes.remove(at);
        if content.focused == id {
            content.focused = next;
        }
        Closed::Done(self.settle(
            before,
            Change {
                panes_changed: true,
                relayout: true,
                closed: vec![closed],
                ..Change::default()
            },
        ))
    }

    /// Close the tab at `index` with its panes.
    pub fn close_tab(&mut self, index: usize) -> Closed<P> {
        if index >= self.tabs.len() {
            return Closed::Unknown;
        }
        if self.tabs.len() == 1 {
            return Closed::LastTab;
        }
        let before = self.focused();
        let was_active = index == self.tabs.active_index();
        let content = self.tabs.close(index).expect("checked above");
        Closed::Done(self.settle(
            before,
            Change {
                active_tab_changed: was_active,
                tab_set_changed: true,
                panes_changed: true,
                relayout: true,
                closed: content.panes,
                ..Change::default()
            },
        ))
    }

    pub fn select_tab(&mut self, index: usize) -> Change<P> {
        if index >= self.tabs.len() || index == self.tabs.active_index() {
            return Change::default();
        }
        let before = self.focused();
        self.tabs.select(index);
        self.settle(
            before,
            Change {
                active_tab_changed: true,
                ..Change::default()
            },
        )
    }

    /// Move a tab to another position; the active tab stays active.
    pub fn move_tab(&mut self, from: usize, to: usize) -> Change<P> {
        let len = self.tabs.len();
        if from == to || from >= len || to >= len {
            return Change::default();
        }
        self.tabs.move_tab(from, to);
        Change {
            tabs_reordered: true,
            ..Change::default()
        }
    }

    /// Focus the pane `id` of the active tab.
    pub fn focus(&mut self, id: PaneId) -> Change<P> {
        let before = self.focused();
        let content = &mut self.tabs.active_mut().content;
        if id == before || !content.contains(id) {
            return Change::default();
        }
        content.focused = id;
        self.settle(before, Change::default())
    }

    /// Focus the pane next to the focused one in `direction`, as laid out
    /// in `area`. A zoomed pane has no visible neighbors: they are found in
    /// the split layout, which is shown again only if there is one.
    pub fn focus_neighbor(&mut self, direction: Direction, area: Rect, gap: f32) -> Change<P> {
        let before = self.focused();
        let content = &mut self.tabs.active_mut().content;
        let zoomed = content.tree.is_zoomed();
        if zoomed {
            content.tree.toggle_zoom(before);
        }
        let Some(id) = PaneTree::neighbor(before, direction, &content.tree.layout(area, gap))
        else {
            if zoomed {
                content.tree.toggle_zoom(before);
            }
            return Change::default();
        };
        content.focused = id;
        self.settle(
            before,
            Change {
                panes_changed: zoomed,
                relayout: zoomed,
                ..Change::default()
            },
        )
    }

    /// Show the focused pane alone, or return to the split layout.
    pub fn toggle_zoom(&mut self) -> Change<P> {
        let content = &mut self.tabs.active_mut().content;
        let zoomed = content.tree.is_zoomed();
        content.tree.toggle_zoom(content.focused);
        let flipped = zoomed != content.tree.is_zoomed();
        Change {
            panes_changed: flipped,
            relayout: flipped,
            ..Change::default()
        }
    }

    /// Move a divider of the active tab to `at` (x for vertical, y for
    /// horizontal dividers).
    pub fn drag_divider(&mut self, divider: &Divider, at: f32) -> Change<P> {
        self.tabs
            .active_mut()
            .content
            .tree
            .drag_divider(divider, at);
        Change {
            relayout: true,
            ..Change::default()
        }
    }

    /// Grow or shrink the focused pane towards `direction` by `pixels`, as
    /// laid out in `area`.
    pub fn resize_focused(
        &mut self,
        direction: Direction,
        pixels: f32,
        area: Rect,
        gap: f32,
    ) -> Change<P> {
        let content = &mut self.tabs.active_mut().content;
        let layout = content.tree.layout(area, gap);
        content
            .tree
            .resize(content.focused, direction, pixels, &layout);
        Change {
            relayout: true,
            ..Change::default()
        }
    }

    /// The focused pane of the active tab.
    fn focused(&self) -> PaneId {
        self.tabs.active().content.focused
    }

    /// Fill in the focus fields: did the active tab's focused pane change
    /// since `before`?
    fn settle(&self, before: PaneId, mut change: Change<P>) -> Change<P> {
        let after = self.focused();
        if after != before {
            change.focus_in = Some(after);
            if !change.closed.iter().any(|p| p.id() == before) {
                change.focus_out = Some(before);
            }
        }
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Fake(PaneId);

    impl Leaf for Fake {
        fn id(&self) -> PaneId {
            self.0
        }
    }

    const AREA: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 201.0,
        height: 101.0,
    };

    fn p(n: u64) -> PaneId {
        PaneId(n)
    }

    fn fake(n: u64) -> Fake {
        Fake(p(n))
    }

    /// The tree's leaves are exactly the panes, and the focused pane is one
    /// of them, in every tab.
    fn invariants(session: &Session<Fake>) {
        for tab in session.iter() {
            let content = &tab.content;
            let mut leaves = content.tree.leaves();
            leaves.sort_by_key(|id| id.0);
            let mut ids: Vec<_> = content.panes.iter().map(|p| p.0).collect();
            ids.sort_by_key(|id| id.0);
            assert_eq!(leaves, ids);
            assert!(content.contains(content.focused));
        }
    }

    fn done(closed: Closed<Fake>) -> Change<Fake> {
        match closed {
            Closed::Done(change) => change,
            Closed::Unknown => panic!("unknown"),
            Closed::LastTab => panic!("last tab"),
        }
    }

    /// Tab 0: panes 1 | 2 (focused 2); tab 1: pane 3, active.
    fn two_tabs() -> Session<Fake> {
        let mut session = Session::new(fake(1));
        session.split(fake(2), Axis::Vertical);
        session.open_tab(fake(3), Placement::End);
        invariants(&session);
        session
    }

    #[test]
    fn split_focuses_the_new_pane() {
        let mut session = Session::new(fake(1));
        let change = session.split(fake(2), Axis::Vertical);
        invariants(&session);
        assert_eq!(session.active().content.focused(), p(2));
        assert_eq!(change.focus_out, Some(p(1)));
        assert_eq!(change.focus_in, Some(p(2)));
        assert!(change.panes_changed && change.relayout);
        assert!(!change.active_tab_changed && !change.tab_set_changed);
    }

    #[test]
    fn closing_the_focused_pane_focuses_the_sibling() {
        let mut session = Session::new(fake(1));
        session.split(fake(2), Axis::Vertical);
        let change = done(session.close_pane(p(2)));
        invariants(&session);
        assert_eq!(change.focus_in, Some(p(1)));
        assert_eq!(change.focus_out, None, "the closed pane gets no report");
        assert_eq!(change.closed, vec![fake(2)]);
        assert!(change.panes_changed && change.relayout);
    }

    #[test]
    fn closing_an_unfocused_pane_keeps_focus() {
        let mut session = Session::new(fake(1));
        session.split(fake(2), Axis::Vertical);
        let change = done(session.close_pane(p(1)));
        invariants(&session);
        assert_eq!(change.focus_in, None);
        assert_eq!(change.focus_out, None);
        assert_eq!(session.active().content.focused(), p(2));
    }

    #[test]
    fn closing_in_a_background_tab_keeps_the_active_focus() {
        let mut session = two_tabs();
        let change = done(session.close_pane(p(2)));
        invariants(&session);
        assert_eq!(change.focus_in, None);
        assert_eq!(change.focus_out, None);
        assert!(!change.active_tab_changed);
        assert_eq!(session.active().content.focused(), p(3));
        assert_eq!(
            session.iter().next().map(|t| t.content.focused()),
            Some(p(1)),
            "the background tab focuses the sibling"
        );
    }

    #[test]
    fn closing_the_zoomed_pane_clears_zoom() {
        let mut session = Session::new(fake(1));
        session.split(fake(2), Axis::Vertical);
        session.split(fake(3), Axis::Horizontal);
        session.toggle_zoom();
        assert!(session.active().content.tree.is_zoomed());
        done(session.close_pane(p(3)));
        invariants(&session);
        assert!(!session.active().content.tree.is_zoomed());
    }

    #[test]
    fn last_pane_of_a_tab_closes_the_tab() {
        let mut session = two_tabs();
        let change = done(session.close_pane(p(3)));
        invariants(&session);
        assert_eq!(session.len(), 1);
        assert!(change.tab_set_changed && change.active_tab_changed);
        assert_eq!(change.focus_in, Some(p(2)));
        assert_eq!(change.focus_out, None);
        assert_eq!(change.closed, vec![fake(3)]);
    }

    #[test]
    fn last_pane_of_the_last_tab_is_last_tab() {
        let mut session = Session::new(fake(1));
        assert!(matches!(session.close_pane(p(1)), Closed::LastTab));
        invariants(&session);
        assert_eq!(session.len(), 1);
        assert_eq!(session.active().content.panes(), &[fake(1)]);
    }

    #[test]
    fn unknown_pane_is_unknown() {
        let mut session = two_tabs();
        assert!(matches!(session.close_pane(p(9)), Closed::Unknown));
        assert!(matches!(session.close_tab(2), Closed::Unknown));
        invariants(&session);
    }

    #[test]
    fn closing_a_background_tab_keeps_the_active_tab_and_focus() {
        let mut session = two_tabs();
        let change = done(session.close_tab(0));
        invariants(&session);
        assert!(change.tab_set_changed);
        assert!(!change.active_tab_changed);
        assert_eq!(change.focus_in, None);
        assert_eq!(session.active_index(), 0, "the index shifted");
        assert_eq!(session.active().content.focused(), p(3));
        assert_eq!(change.closed, vec![fake(1), fake(2)]);
    }

    #[test]
    fn closing_the_active_tab_activates_a_neighbour() {
        let mut session = two_tabs();
        let change = done(session.close_tab(1));
        invariants(&session);
        assert!(change.active_tab_changed && change.tab_set_changed);
        assert_eq!(change.focus_in, Some(p(2)));
        assert_eq!(change.focus_out, None);
    }

    #[test]
    fn select_tab_reports_focus_moves_and_ignores_noops() {
        let mut session = two_tabs();
        let change = session.select_tab(0);
        invariants(&session);
        assert!(change.active_tab_changed);
        assert!(!change.tab_set_changed && !change.relayout);
        assert_eq!(change.focus_out, Some(p(3)));
        assert_eq!(change.focus_in, Some(p(2)));
        assert!(session.select_tab(0).is_empty(), "already active");
        assert!(session.select_tab(5).is_empty(), "out of range");
    }

    #[test]
    fn open_tab_moves_focus_and_shifts_indices() {
        let mut session = Session::new(fake(1));
        let change = session.open_tab(fake(2), Placement::AfterActive);
        invariants(&session);
        assert!(change.active_tab_changed && change.tab_set_changed);
        assert!(change.panes_changed && change.relayout);
        assert_eq!(change.focus_out, Some(p(1)));
        assert_eq!(change.focus_in, Some(p(2)));
        assert_eq!(session.active_index(), 1);
    }

    #[test]
    fn move_tab_follows_the_active_tab_without_moving_focus() {
        let mut session = two_tabs();
        let change = session.move_tab(1, 0);
        invariants(&session);
        assert!(change.tabs_reordered);
        assert!(!change.active_tab_changed);
        assert_eq!(change.focus_in, None);
        assert_eq!(session.active_index(), 0);
        assert_eq!(session.active().content.focused(), p(3));
        assert!(session.move_tab(0, 0).is_empty());
        assert!(session.move_tab(0, 2).is_empty());
    }

    #[test]
    fn focus_ignores_other_tabs_and_unknown_panes() {
        let mut session = two_tabs();
        assert!(session.focus(p(1)).is_empty(), "pane of another tab");
        assert!(session.focus(p(9)).is_empty());
        assert!(session.focus(p(3)).is_empty(), "already focused");
        session.select_tab(0);
        let change = session.focus(p(1));
        invariants(&session);
        assert_eq!(change.focus_out, Some(p(2)));
        assert_eq!(change.focus_in, Some(p(1)));
    }

    #[test]
    fn focus_neighbor_leaves_zoom_only_when_there_is_a_neighbour() {
        let mut session = Session::new(fake(1));
        session.split(fake(2), Axis::Vertical);
        session.toggle_zoom();
        assert!(
            session
                .focus_neighbor(Direction::Right, AREA, 1.0)
                .is_empty(),
            "nothing right of pane 2"
        );
        assert!(session.active().content.tree.is_zoomed(), "still zoomed");

        let change = session.focus_neighbor(Direction::Left, AREA, 1.0);
        invariants(&session);
        assert_eq!(change.focus_in, Some(p(1)));
        assert!(change.panes_changed && change.relayout);
        assert!(!session.active().content.tree.is_zoomed());

        let change = session.focus_neighbor(Direction::Right, AREA, 1.0);
        assert_eq!(change.focus_in, Some(p(2)));
        assert!(!change.relayout, "no zoom to leave");
    }

    #[test]
    fn zoom_on_a_single_pane_changes_nothing() {
        let mut session = Session::new(fake(1));
        assert!(session.toggle_zoom().is_empty());
        session.split(fake(2), Axis::Vertical);
        let change = session.toggle_zoom();
        assert!(change.panes_changed && change.relayout);
        assert!(session.toggle_zoom().relayout, "and back");
    }
}
