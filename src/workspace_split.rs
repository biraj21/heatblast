//! Two of a worktree's tabs side by side.
//!
//! A worktree keeps one list of tabs, however they're shown: the left
//! pane's first, then the right's. A [`Split`] only says where the right
//! ones start. So everything that goes through a worktree's tabs (asking
//! before a running program or an unsaved file is closed, saving terminals)
//! sees them all without knowing about panes.
//!
//! Neither pane is ever empty: one goes with its last tab.
//! [`Session::active`] is the tab shown in the pane used last, which has the
//! keyboard unless a sidebar or a dialog does, and [`Split::other`] is the
//! one shown in the other.

use std::ops::Range;
use std::path::Path;

use gpui::{
    AnyElement, Context, CursorStyle, DispatchPhase, DragMoveEvent, HitboxBehavior, MouseDownEvent,
    MouseUpEvent, Pixels, Point, Window, div, prelude::*, px,
};

use super::{CENTRE_MIN_WIDTH, DraggedTab, Item, NoPreview, Session, Workspace};
use crate::theme;

/// Neither pane is dragged narrower than this, and the sidebars give way
/// until both have it: narrower, a diff's header has no room for the file's
/// name beside Discard. In a window too small even then, they share it.
const PANE_MIN_WIDTH: f32 = CENTRE_MIN_WIDTH;
/// The line between the panes.
const DIVIDER_WIDTH: f32 = 1.;
/// How near a side of the content a tab is dropped to split it there, as a
/// share of its width. In between, a tab let go of stays where it was.
const DROP_SHARE: f32 = 1. / 3.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    Left,
    Right,
}

impl Side {
    pub(super) fn other(self) -> Self {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Split {
    /// Where the right pane's tabs start in the worktree's list.
    pub(super) start: usize,
    /// The tab shown in the pane that wasn't used last.
    pub(super) other: usize,
    /// The left pane's share of the width.
    pub(super) share: f32,
}

impl Split {
    pub(super) const EVEN: f32 = 0.5;
}

/// Where a new terminal goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// The pane used last when it's asked for.
    Here,
    /// This one, whichever is used last by then: its + was clicked, say.
    In(Side),
    /// A pane of its own on the right, beside the only tab.
    Beside,
}

/// How far the tabs are scrolled, in each place they're drawn.
#[derive(Default)]
pub(super) struct TabScroll {
    /// Those of the left pane, or of the only one, across the top.
    pub(super) left: gpui::ScrollHandle,
    pub(super) right: gpui::ScrollHandle,
    /// The list in the sidebar.
    pub(super) list: gpui::ScrollHandle,
}

/// A worktree's tabs. Every change to `items`, `active` and `split` is made
/// here, so they always agree.
impl Session {
    /// The pane the tab at `ix` is in: the left one while there's only one.
    pub(super) fn side_of(&self, ix: usize) -> Side {
        match self.split {
            Some(split) if ix >= split.start => Side::Right,
            _ => Side::Left,
        }
    }

    /// Where a pane's tabs are in the list.
    pub(super) fn pane(&self, side: Side) -> Range<usize> {
        let len = self.items.len();
        let start = self.split.map_or(len, |split| split.start.min(len));
        match side {
            Side::Left => 0..start,
            Side::Right => start..len,
        }
    }

    /// The tab shown in a pane, if there are that pane and a tab in it.
    pub(super) fn shown_in(&self, side: Side) -> Option<usize> {
        if self.side_of(self.active) == side {
            (self.active < self.items.len()).then_some(self.active)
        } else {
            self.split.map(|split| split.other)
        }
    }

    pub(super) fn is_shown(&self, ix: usize) -> bool {
        self.shown_in(self.side_of(ix)) == Some(ix)
    }

    /// The tabs on screen while the worktree is: one, or one a pane.
    pub(super) fn shown_items(&self) -> impl Iterator<Item = &Item> {
        [Side::Left, Side::Right]
            .into_iter()
            .filter_map(|side| self.items.get(self.shown_in(side)?))
    }

    /// Shows the tab at `ix`, in the pane it's in, which is then the one
    /// used last.
    pub(super) fn show(&mut self, ix: usize) {
        if ix >= self.items.len() {
            return;
        }
        let across = self.side_of(ix) != self.side_of(self.active);
        if across && let Some(split) = &mut self.split {
            split.other = self.active;
        }
        self.active = ix;
    }

    /// Where a new tab goes. A file or a diff goes to the pane that already
    /// shows one, so it doesn't cover the agent in the other; anything else
    /// to the pane used last.
    fn side_for(&self, item: &Item) -> Side {
        let here = self.side_of(self.active);
        let reads = |side| {
            let shown = self.shown_in(side).and_then(|ix| self.items.get(ix));
            shown.is_some_and(|item| !matches!(item, Item::Terminal { .. }))
        };
        if !matches!(item, Item::Terminal { .. }) && !reads(here) && reads(here.other()) {
            here.other()
        } else {
            here
        }
    }

    /// Adds a tab and shows it, after the one shown there, as in other
    /// editors.
    pub(super) fn insert(&mut self, item: Item) -> usize {
        let side = self.side_for(&item);
        self.insert_in(side, item)
    }

    /// The same, in a pane of choice, or the only one.
    pub(super) fn insert_in(&mut self, side: Side, item: Item) -> usize {
        let shown = self
            .shown_in(side)
            .or(self.shown_in(self.side_of(self.active)));
        let ix = shown.map_or(0, |shown| shown + 1);
        let side = shown.map_or(Side::Left, |shown| self.side_of(shown));
        self.put(ix, side, item);
        self.show(ix);
        ix
    }

    /// Adds a tab on the right, beside what's shown. With two panes already,
    /// or nothing to be beside, it goes where any new one would.
    pub(super) fn insert_beside(&mut self, item: Item) -> usize {
        if self.split.is_some() || self.items.is_empty() {
            return self.insert(item);
        }
        let ix = self.items.len();
        self.items.push(item);
        self.split = Some(Split {
            start: ix,
            other: self.active,
            share: Split::EVEN,
        });
        self.active = ix;
        ix
    }

    /// Puts a tab at `ix`, or as near as the pane on `side` allows, and says
    /// where that is. What's shown stays shown.
    pub(super) fn put(&mut self, ix: usize, side: Side, item: Item) -> usize {
        let pane = match self.split {
            Some(_) => self.pane(side),
            None => 0..self.items.len(),
        };
        let ix = ix.clamp(pane.start, pane.end);
        let first = self.items.is_empty();
        self.items.insert(ix, item);
        if !first && ix <= self.active {
            self.active += 1;
        }
        if let Some(split) = &mut self.split {
            if ix <= split.other {
                split.other += 1;
            }
            if side == Side::Left {
                split.start += 1;
            }
        }
        ix
    }

    /// Moves the tab at `from` to where the one at `to` is, which makes room
    /// for it. In the same pane, what's shown stays shown. In the other, it's
    /// shown there.
    pub(super) fn move_item(&mut self, from: usize, to: usize) {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return;
        }
        let side = self.side_of(to);
        if self.side_of(from) != side {
            if let Some(item) = self.remove(from) {
                let to = if from < to { to - 1 } else { to };
                self.put(to, side, item);
                self.show(to);
            }
            return;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        let moved = |shown: usize| {
            if shown == from {
                to
            } else if from < shown && to >= shown {
                shown - 1
            } else if from > shown && to <= shown {
                shown + 1
            } else {
                shown
            }
        };
        self.active = moved(self.active);
        if let Some(split) = &mut self.split {
            split.other = moved(split.other);
        }
    }

    /// Moves the tab at `from` after the last one of a pane.
    pub(super) fn move_to_end(&mut self, from: usize, side: Side) {
        if self.side_of(from) == side {
            self.move_item(from, self.pane(side).end.saturating_sub(1));
        } else if let Some(item) = self.remove(from) {
            // The pane it left may have gone with it.
            let end = match self.split {
                Some(_) => self.pane(side).end,
                None => self.items.len(),
            };
            self.put(end, side, item);
            self.show(end);
        }
    }

    /// Takes a tab away; the one to its right in its pane is shown next, or
    /// the new last. With a pane's last tab the pane goes, and the other's
    /// is the one used last.
    pub(super) fn remove(&mut self, ix: usize) -> Option<Item> {
        if ix >= self.items.len() {
            return None;
        }
        let side = self.side_of(ix);
        let pane = self.pane(side);
        if pane.len() == 1
            && let Some(kept) = self.shown_in(side.other())
        {
            self.active = kept;
            self.split = None;
        }
        let item = self.items.remove(ix);
        let last = pane.end - 1;
        let next = |shown: usize| {
            if ix < shown || (ix == shown && shown == last) {
                shown.saturating_sub(1)
            } else {
                shown
            }
        };
        self.active = next(self.active);
        if let Some(split) = &mut self.split {
            split.other = next(split.other);
            if ix < split.start {
                split.start -= 1;
            }
        }
        Some(item)
    }

    /// Takes away the tabs `keep` says no to.
    pub(super) fn retain(&mut self, keep: impl Fn(&Item) -> bool) {
        for ix in (0..self.items.len()).rev() {
            if !keep(&self.items[ix]) {
                self.remove(ix);
            }
        }
    }

    /// Sends the tab at `ix` to the pane on `side`, making that pane if
    /// there's only one, and shows it there. The pane it leaves goes if it
    /// was its last. Says whether anything changed: a worktree's only tab
    /// has nothing to be beside.
    pub(super) fn send(&mut self, ix: usize, side: Side) -> bool {
        if !self.can_send(ix, side) {
            return false;
        }
        if self.split.is_none() {
            let Some(item) = self.remove(ix) else {
                return false;
            };
            // One of those left is shown where it was.
            let shown = self.active;
            let (at, start, other) = match side {
                Side::Left => (0, 1, shown + 1),
                Side::Right => (self.items.len(), self.items.len(), shown),
            };
            self.items.insert(at, item);
            self.active = at;
            self.split = Some(Split {
                start,
                other,
                share: Split::EVEN,
            });
        } else if self.pane(side.other()).len() == 1 {
            // Its pane goes, and the tabs keep their order.
            self.split = None;
            self.active = ix;
        } else if let Some(item) = self.remove(ix) {
            self.insert_in(side, item);
        }
        true
    }

    /// Whether [`Self::send`] would do anything.
    pub(super) fn can_send(&self, ix: usize, side: Side) -> bool {
        ix < self.items.len()
            && match self.split {
                None => self.items.len() > 1,
                Some(_) => self.side_of(ix) != side,
            }
    }

    /// Splits where a saved worktree was split: the first `start` tabs on
    /// the left, with these two shown.
    pub(super) fn split_at(&mut self, start: usize, left: usize, right: usize, share: f32) {
        let fits = left < start && (start..self.items.len()).contains(&right);
        if self.split.is_some() || !fits {
            return;
        }
        let used_right = self.active >= start;
        let (active, other) = if used_right {
            (right, left)
        } else {
            (left, right)
        };
        self.active = active;
        self.split = Some(Split {
            start,
            other,
            share: sound_share(share),
        });
    }

    /// Scrolls the tab at `ix` into view, wherever the tabs are drawn.
    pub(super) fn reveal_tab(&self, ix: usize) {
        let scroll = &self.tab_scroll;
        match self.split {
            Some(split) if ix >= split.start => {
                // In the list, a line between the panes' tabs comes first.
                scroll.list.scroll_to_item(ix + 1);
                scroll.right.scroll_to_item(ix - split.start);
            }
            _ => {
                scroll.list.scroll_to_item(ix);
                scroll.left.scroll_to_item(ix);
            }
        }
    }

    /// The same for each tab shown, last the one used last.
    pub(super) fn reveal_shown(&self) {
        for side in [self.side_of(self.active).other(), self.side_of(self.active)] {
            if let Some(ix) = self.shown_in(side) {
                self.reveal_tab(ix);
            }
        }
    }

    /// Whether the list, the split and what's shown agree.
    pub(super) fn is_sound(&self) -> bool {
        let len = self.items.len();
        let split = self.split.is_none_or(|split| {
            (1..len).contains(&split.start)
                && split.other < len
                && self.side_of(split.other) != self.side_of(self.active)
                && split.share == sound_share(split.share)
        });
        split && (self.active < len || (len == 0 && self.active == 0))
    }
}

/// A share that leaves both panes something, whatever was asked or saved.
pub(super) fn sound_share(share: f32) -> f32 {
    if share.is_finite() {
        share.clamp(0.05, 0.95)
    } else {
        Split::EVEN
    }
}

/// How wide the left pane is drawn, in a centre this wide.
fn left_width(centre: f32, share: f32) -> f32 {
    let room = (centre - DIVIDER_WIDTH).max(0.);
    let least = PANE_MIN_WIDTH.min(room / 2.);
    (room * share).clamp(least, room - least).round()
}

/// The share that draws the divider at `x`, or as near as the panes allow.
fn share_at(centre: f32, x: f32) -> f32 {
    let room = (centre - DIVIDER_WIDTH).max(1.);
    sound_share(left_width(centre, sound_share(x / room)) / room)
}

/// Which side a tab let go of at `x`, a share of the content's width, goes
/// to when there's one pane.
fn split_side(x: f32) -> Option<Side> {
    if x < DROP_SHARE {
        Some(Side::Left)
    } else if x > 1. - DROP_SHARE {
        Some(Side::Right)
    } else {
        None
    }
}

/// The line between the panes being dragged.
pub(super) struct DraggedDivider;

/// A tab being dragged, for where over the content it would go.
pub(super) struct TabDrag {
    worktree: std::path::PathBuf,
    item: Item,
    /// The side it would go to if it were let go of now.
    side: Option<Side>,
}

impl Workspace {
    /// The least the centre gives up to the sidebars: room for both panes
    /// if the worktree shown has two.
    pub(super) fn centre_min_width(&self) -> f32 {
        if self.selected_split().is_some() {
            2. * PANE_MIN_WIDTH + DIVIDER_WIDTH
        } else {
            CENTRE_MIN_WIDTH
        }
    }

    fn selected_split(&self) -> Option<Split> {
        self.sessions.get(self.selected.as_ref()?)?.split
    }

    // ---------- Moving tabs ----------

    /// Sends the shown tab to the other side: into a pane of its own, or
    /// back from it. A worktree's only tab gets a new terminal beside it.
    pub(super) fn send_tab_across(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&path) else {
            return;
        };
        if session.split.is_none() && session.items.len() == 1 {
            if !std::mem::replace(&mut session.splitting, true) {
                self.open_terminal_in(&path, Place::Beside, window, cx);
            }
            return;
        }
        let (ix, side) = (session.active, session.side_of(session.active).other());
        self.send_tab(&path, ix, side, window, cx);
    }

    /// Sends a tab to the pane on `side` and gives it the keyboard.
    fn send_tab(
        &mut self,
        worktree: &Path,
        ix: usize,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_tabs(worktree, window, cx, |session| {
            if session.send(ix, side) {
                session.reveal_shown();
            }
        });
        self.focus_shown_tab(worktree, window, cx);
    }

    /// Gives the keyboard to the tab shown, if its worktree is and no
    /// dialog has it.
    pub(super) fn focus_shown_tab(
        &mut self,
        worktree: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_deref() == Some(worktree) && self.modal.is_none() {
            window.focus(&self.fallback_focus(cx), cx);
        }
    }

    /// Gives a pane the keyboard. With only one, the key is left to
    /// whatever else takes it.
    pub(super) fn focus_pane(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.selected.clone().and_then(|path| {
            let session = self.sessions.get(&path)?;
            session.split?;
            Some((session.shown_in(side)?, path))
        });
        match shown {
            Some((ix, path)) => self.activate(&path, ix, window, cx),
            None => cx.propagate(),
        }
    }

    /// The mouse was pressed in a pane: it's the one used last from now on.
    /// What's pressed may then take the keyboard for a part of itself.
    fn pane_pressed(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone().filter(|_| self.modal.is_none()) else {
            return;
        };
        let Some(session) = self.sessions.get(&path) else {
            return;
        };
        if session.side_of(session.active) != side
            && let Some(ix) = session.shown_in(side)
        {
            self.change_tabs(&path, window, cx, |session| session.show(ix));
        }
    }

    /// The mouse was pressed in the content. If nothing there took the
    /// keyboard, such as a terminal's margin or a file's bar, what's shown
    /// gets it, before the window does.
    pub(super) fn content_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_none() && !window.default_prevented() {
            window.focus(&self.fallback_focus(cx), cx);
            window.prevent_default();
        }
    }

    /// The pane used last is the one with the keyboard, however it got it:
    /// a file dropped on a terminal gives it the keyboard without a click.
    pub(super) fn follow_keyboard(&mut self, window: &Window, cx: &Context<Self>) {
        let Some(session) = self
            .selected
            .as_ref()
            .and_then(|path| self.sessions.get_mut(path))
        else {
            return;
        };
        let Some(split) = session.split else {
            return;
        };
        let focused = session
            .items
            .get(split.other)
            .and_then(|item| item.focus_handle(cx))
            .is_some_and(|handle| handle.contains_focused(window, cx));
        if focused {
            session.show(split.other);
        }
    }

    // ---------- Dragging ----------

    /// A tab started being dragged. The move that starts it can already be
    /// over the content.
    pub(super) fn tab_drag_started(
        &mut self,
        dragged: &DraggedTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_drag = Some(TabDrag {
            worktree: dragged.worktree.clone(),
            item: dragged.item.clone(),
            side: self.drop_side(&dragged.worktree, &dragged.item, window.mouse_position()),
        });
        cx.notify();
    }

    /// Forgets a drag that ended, wherever it did. Pressing a tab takes the
    /// keyboard from what's shown, and only a click gives it back, so this
    /// does.
    pub(super) fn end_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_drag.is_none() || cx.has_active_drag() {
            return;
        }
        self.tab_drag = None;
        cx.defer_in(window, |this, window, cx| {
            if this.focus_handle.is_focused(window) {
                window.focus(&this.fallback_focus(cx), cx);
            }
        });
    }

    /// Where a dragged tab would go, if let go of at `position`.
    fn drop_side(&self, worktree: &Path, item: &Item, position: Point<Pixels>) -> Option<Side> {
        let content = self.content_bounds.get();
        if self.selected.as_deref() != Some(worktree) || !content.contains(&position) {
            return None;
        }
        let ix = self.tab_position(worktree, item)?;
        let session = self.sessions.get(worktree)?;
        let (x, width) = ((position.x - content.left()) / px(1.), content.size.width);
        let side = match session.split {
            None => split_side(x / (width / px(1.)))?,
            Some(split) if x < left_width(width / px(1.), split.share) => Side::Left,
            Some(_) => Side::Right,
        };
        session.can_send(ix, side).then_some(side)
    }

    pub(super) fn tab_dragged(
        &mut self,
        event: &DragMoveEvent<DraggedTab>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dragged = event.drag(cx);
        let side = self.drop_side(&dragged.worktree, &dragged.item, event.event.position);
        if let Some(drag) = &mut self.tab_drag
            && drag.side != side
        {
            drag.side = side;
            cx.notify();
        }
    }

    /// The mouse was let go of over the content, maybe with a tab: where it
    /// is now says which side, whatever was highlighted a frame before.
    fn released(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        // A dialog that opened meanwhile is over the content.
        if self.modal.is_some() || !cx.has_active_drag() {
            return;
        }
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        cx.stop_active_drag(window);
        cx.stop_propagation();
        cx.notify();
        let side = self.drop_side(&drag.worktree, &drag.item, at);
        let ix = self.tab_position(&drag.worktree, &drag.item);
        match (ix, side) {
            (Some(ix), Some(side)) => self.send_tab(&drag.worktree, ix, side, window, cx),
            _ => self.focus_shown_tab(&drag.worktree, window, cx),
        }
    }

    pub(super) fn resize_panes(
        &mut self,
        event: &DragMoveEvent<DraggedDivider>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let split = self
            .selected
            .as_ref()
            .and_then(|path| self.sessions.get_mut(path))
            .and_then(|session| session.split.as_mut());
        let Some(split) = split else {
            return;
        };
        let x = (event.event.position.x - event.bounds.left()) / px(1.);
        let share = share_at(event.bounds.size.width / px(1.), x);
        if split.share != share {
            split.share = share;
            cx.notify();
        }
    }

    // ---------- Drawing ----------

    /// The worktree's tabs across the top: a row, or one over each pane.
    pub(super) fn render_tab_rows(
        &self,
        path: &Path,
        centre: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(split) = self.sessions.get(path).and_then(|s| s.split) else {
            return self.render_tab_bar(path, None, cx);
        };
        let left = self.render_tab_bar(path, Some(Side::Left), cx);
        let right = self.render_tab_bar(path, Some(Side::Right), cx);
        side_by_side("tab-row", left_width(centre, split.share), left, right)
            .flex_none()
            .into_any_element()
    }

    /// What the worktree shows under its tabs: one, or two side by side.
    pub(super) fn render_panes(
        &self,
        path: &Path,
        centre: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let session = self.sessions.get(path);
        let Some((session, split)) = session.and_then(|s| Some((s, s.split?))) else {
            let shown = session.and_then(Session::active_item).cloned();
            return self.render_item(path, shown, false, cx);
        };
        let left_width = left_width(centre, split.share);
        let mut pane = |side: Side, width: f32| {
            let shown = session.shown_in(side).and_then(|ix| session.items.get(ix));
            // Without its margin, a terminal in the smallest pane still
            // has its least columns (`MIN_COLS`).
            let tight = width < 200.;
            div()
                .debug_selector(move || format!("pane-{side:?}"))
                .size_full()
                .relative()
                .overflow_hidden()
                .child(self.render_item(path, shown.cloned(), tight, cx))
                .child(Self::press_listener(side, cx))
                .into_any_element()
        };
        let left = pane(Side::Left, left_width);
        let right = pane(Side::Right, centre - DIVIDER_WIDTH - left_width);
        side_by_side("pane", left_width, left, right)
            .h_full()
            .into_any_element()
    }

    /// Hears every press in a pane, before what's in it does. GPUI's own
    /// listeners don't hear one on what blocks the mouse for what's under
    /// it, such as a file's header over the diff.
    fn press_listener(side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        gpui::canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    // Not through a menu or a dialog over it.
                    if phase == DispatchPhase::Capture && hitbox.should_handle_scroll(window) {
                        let _ =
                            workspace.update(cx, |this, cx| this.pane_pressed(side, window, cx));
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }

    /// Notes where the content is each time it's drawn, and hears a tab
    /// being let go of there. It isn't GPUI's `on_drop`, which doesn't hear
    /// one on what blocks the mouse, such as a file's header over the diff,
    /// and a quick drag is over before [`Self::render_tab_drop`] covers it.
    pub(super) fn drop_listener(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let content = self.content_bounds.clone();
        let workspace = cx.entity().downgrade();
        gpui::canvas(
            move |bounds, _, _| content.set(bounds),
            move |bounds, _, window, _| {
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && bounds.contains(&event.position) {
                        let _ = workspace
                            .update(cx, |this, cx| this.released(event.position, window, cx));
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }

    /// Over the content while one of its tabs is dragged: shows the room it
    /// would get. Drawn from what the last move
    /// found, never by hover (see "Hover only makes things visible" in the
    /// notes).
    pub(super) fn render_tab_drop(&self, path: &Path, centre: f32) -> Option<AnyElement> {
        let drag = self.tab_drag.as_ref().filter(|d| d.worktree == path)?;
        let split = self.sessions.get(path)?.split;
        let highlight = drag.side.map(|side| {
            let width = match (split, side) {
                (None, _) => centre / 2.,
                (Some(split), Side::Left) => left_width(centre, split.share),
                (Some(split), Side::Right) => {
                    centre - DIVIDER_WIDTH - left_width(centre, split.share)
                }
            };
            div()
                .debug_selector(|| "tab-drop-highlight".into())
                .absolute()
                .top_0()
                .bottom_0()
                .w(px(width))
                .map(|el| match side {
                    Side::Left => el.left_0(),
                    Side::Right => el.right_0(),
                })
                .bg(theme::accent().opacity(0.16))
        });
        Some(
            div()
                .id("tab-drop")
                .absolute()
                .inset_0()
                // What's under it doesn't hear of the drag: a program that
                // has the mouse would be told of every move.
                .occlude()
                .children(highlight)
                .into_any_element(),
        )
    }
}

/// Two elements with the line between the panes, which can be dragged.
/// What's in each has ids of its own: both panes can show a diff.
fn side_by_side(
    name: &'static str,
    left_width: f32,
    left: AnyElement,
    right: AnyElement,
) -> gpui::Div {
    div()
        .relative()
        .w_full()
        .flex()
        .child(
            div()
                .id((name, 0usize))
                .flex_none()
                .w(px(left_width))
                .h_full()
                .child(left),
        )
        .child(div().flex_none().w(px(DIVIDER_WIDTH)).bg(theme::border()))
        .child(
            div()
                .id((name, 1usize))
                .flex_1()
                .min_w_0()
                .h_full()
                .child(right),
        )
        .child(
            div()
                .id((name, 2usize))
                .debug_selector(move || format!("{name}-divider"))
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(left_width - 3.))
                .w(px(DIVIDER_WIDTH + 6.))
                // A press here isn't the start of a selection in a terminal.
                .occlude()
                .cursor(CursorStyle::ResizeLeftRight)
                .on_drag(DraggedDivider, |_, _, _, cx| cx.new(|_| NoPreview)),
        )
}
