//! A worktree's tabs: one per terminal, open file and diff. They're across
//! the top, as in other editors, or a list in the lower part of the left
//! sidebar, where long titles fit and nothing gets narrower for them. While
//! that sidebar is hidden they're across the top either way.
//!
//! With two of them side by side (`workspace_split.rs`), there's a row over
//! each pane; the sidebar still has one list, with a line between the two
//! panes' tabs.

use std::path::Path;

use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, SharedString, div, point, prelude::*, px,
    relative,
};

use super::split::{Place, Side};
use super::{
    CHANGES_ICON, DraggedTab, DropOnto, Item, Session, TabLabel, Workspace, close_icon, flames,
    icon_button, shortcut, sidebar_hint, tab_folder_hint, unsaved_dot,
};
use crate::editor::Disk;
use crate::icons::Icon;
use crate::{file_icons, paths, theme, truncated};

/// How tall the tabs' part of the sidebar is, and at most how much of the
/// sidebar in a short window. It doesn't follow the number of tabs, so the
/// projects above keep their place.
const SIDE_HEIGHT: f32 = 300.;
const SIDE_SHARE: f32 = 0.38;

/// The least room a tab's folder hint is left with, beside a long title:
/// this share of a row in the sidebar, so a narrow one keeps short titles
/// whole, and of the widest tab across the top. Hover tells the rest.
const HINT_SHARE: f32 = 0.15;
const TOP_MAX_WIDTH: f32 = 240.;

/// What a tab says, wherever it's drawn.
struct Tab {
    /// An icon before the title. A terminal has none without an agent.
    marker: Option<AnyElement>,
    title: SharedString,
    /// Tells it from another with the same title.
    detail: Option<String>,
    /// What it says on hover, if that's more than the title: a file's path
    /// in the worktree.
    whole: Option<SharedString>,
    /// Its file was deleted.
    faded: bool,
    dirty: bool,
}

impl Workspace {
    /// Puts the tabs in the left sidebar, opening it, or across the top.
    pub(super) fn show_side_tabs(&mut self, side: bool, cx: &mut Context<Self>) {
        let layout = &mut self.config.layout;
        layout.side_tabs = side;
        layout.left.open |= side;
        self.tabs_moved();
        self.save_config(cx);
        cx.notify();
    }

    /// The tabs are drawn in the other place now: how far they were
    /// scrolled there means nothing here, but the one shown is in view.
    pub(super) fn tabs_moved(&mut self) {
        for session in self.sessions.values() {
            let scroll = &session.tab_scroll;
            for place in [&scroll.left, &scroll.right, &scroll.list] {
                place.set_offset(point(px(0.), px(0.)));
            }
            session.reveal_shown();
        }
    }

    /// What the tab of `item`, one of `session`'s, says. `names` are those of
    /// all its open files: ones with the same name are told apart by folder.
    fn tab(
        &self,
        path: &Path,
        session: &Session,
        item: &Item,
        names: &[String],
        cx: &Context<Self>,
    ) -> Tab {
        match item {
            Item::Terminal { view, number } => {
                let view = view.read(cx);
                let flame = view.flame().map(|flame| {
                    let id = ("tab-flame", *number);
                    self.render_flame(id, flame.heat, flames::sentence(flame.heat, &flame.who, 1))
                });
                Tab {
                    marker: flame.map(|flame| flame.into_any_element()),
                    title: view
                        .title()
                        .unwrap_or_else(|| format!("Terminal {number}").into()),
                    detail: None,
                    whole: None,
                    faded: false,
                    dirty: false,
                }
            }
            Item::Editor(editor) => {
                let editor = editor.read(cx);
                let name = editor.name();
                let detail = (names.iter().filter(|n| **n == name).count() > 1)
                    .then(|| tab_folder_hint(editor.path().parent().unwrap_or(path)));
                // From the worktree, whose own path is in the heading.
                let within = editor.path().strip_prefix(path).unwrap_or(editor.path());
                let marker = file_icons::file_icon(editor.path()).into_any_element();
                Tab {
                    marker: Some(marker),
                    title: name.into(),
                    detail,
                    whole: Some(paths::display(within).into()),
                    faded: *editor.disk() == Disk::Deleted,
                    dirty: editor.is_dirty(),
                }
            }
            Item::Local => {
                let n = session.scm.changed_files;
                Tab {
                    marker: Some(CHANGES_ICON.view(theme::yellow()).into_any_element()),
                    title: match n {
                        0 => "Changes".into(),
                        n => format!("Changes ({n})").into(),
                    },
                    detail: None,
                    whole: None,
                    faded: false,
                    dirty: false,
                }
            }
            Item::Since => {
                let since = session.diff.since();
                let changes = self.worktree(path).and_then(|w| w.changes());
                Tab {
                    marker: Some(CHANGES_ICON.view(theme::muted()).into_any_element()),
                    title: match changes {
                        Some(n) if n > 0 => format!("Since {since} ({n})").into(),
                        _ => format!("Since {since}").into(),
                    },
                    detail: None,
                    whole: None,
                    faded: false,
                    dirty: false,
                }
            }
        }
    }

    /// One pane's tabs, as rows of the sidebar's list if `side`, or else to
    /// go side by side: click to show, middle-click or × to close, drag to
    /// reorder or to the other pane.
    fn render_tabs(
        &self,
        path: &Path,
        pane: Side,
        side: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(session) = self.sessions.get(path) else {
            return Vec::new();
        };
        let names: Vec<String> = session
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Editor(editor) => Some(editor.read(cx).name()),
                _ => None,
            })
            .collect();
        let range = session.pane(pane);
        let mut elements = Vec::with_capacity(range.len() + 2);
        for ix in range {
            let Some(item) = session.items.get(ix) else {
                break;
            };
            let Tab {
                marker,
                title,
                detail,
                whole,
                faded,
                dirty,
            } = self.tab(path, session, item, &names, cx);
            let is_active = ix == session.active;
            // Shown in the pane without the keyboard: told apart by its
            // title, which is as muted as the tabs that aren't shown.
            let is_shown = is_active || session.is_shown(ix);
            let group: SharedString = format!("tab-{ix}").into();
            let worktree = path.to_path_buf();
            let dragged = DraggedTab {
                worktree: worktree.clone(),
                item: item.clone(),
                title: title.clone(),
                escape: Default::default(),
            };
            let (close_path, middle_path, click_path) =
                (worktree.clone(), worktree.clone(), worktree.clone());
            let (close_item, middle_item, click_item, drop_item) =
                (item.clone(), item.clone(), item.clone(), item.clone());
            // On hover, a file's path in the worktree, or another tab's whole title:
            // if the title is cut off, or its folder is told in short.
            let key: SharedString = format!("tab:{ix}").into();
            let tooltip = truncated::tooltip(
                key.clone(),
                whole.unwrap_or_else(|| title.clone()),
                detail.is_some(),
                &self.cut_labels,
            );
            let label = truncated::label_without_tooltip(key, title, None, &self.cut_labels);
            let element = div()
                .id(("tab", ix))
                .debug_selector(|| format!("tab-{ix}"))
                .group(group.clone())
                .tooltip(tooltip)
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .pr_1()
                .cursor_pointer()
                .map(|el| {
                    if side {
                        el.w_full().h(px(30.)).pl_2().rounded_md()
                    } else {
                        el.max_w(px(TOP_MAX_WIDTH))
                            .h_full()
                            .pl_3()
                            .border_r_1()
                            .border_color(theme::border())
                    }
                })
                .text_color(if is_active {
                    theme::text()
                } else {
                    theme::muted()
                })
                .when(is_shown, |el| {
                    el.bg(if side {
                        theme::selected()
                    } else {
                        theme::app_bg()
                    })
                })
                .when(!is_shown, |el| el.hover(|s| s.bg(theme::hover())))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate_tab(&click_path, &click_item, window, cx)
                }))
                .on_mouse_up(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| {
                        this.close_tab(&middle_path, &middle_item, window, cx)
                    }),
                )
                .on_drag(dragged, {
                    let workspace = cx.entity().downgrade();
                    move |tab, _, window, cx| {
                        // Before any key binding, wherever the keyboard is.
                        tab.escape.get_or_init(|| {
                            cx.intercept_keystrokes(|event, window, cx| {
                                if event.keystroke.key == "escape" {
                                    cx.stop_active_drag(window);
                                    cx.stop_propagation();
                                }
                            })
                        });
                        let _ =
                            workspace.update(cx, |this, cx| this.tab_drag_started(tab, window, cx));
                        cx.new(|_| TabLabel(tab.title.clone()))
                    }
                })
                .drag_over::<DraggedTab>(|style, _, _, _| style.bg(theme::selected()))
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    this.drop_tab(dragged, DropOnto::Tab(drop_item.clone()), window, cx)
                }))
                .when(side || marker.is_some(), |el| {
                    el.child(
                        // As wide as an icon, so titles line up in the list.
                        div()
                            .flex_none()
                            .when(side, |el| el.w(px(16.)).flex().justify_center())
                            .children(marker),
                    )
                })
                .child(
                    div()
                        .debug_selector(|| format!("tab-title-{ix}"))
                        .min_w_0()
                        .flex()
                        .when(side, |el| el.flex_auto())
                        .when(faded, |el| el.line_through().text_color(theme::faint()))
                        .child(label),
                )
                .children(detail.map(|detail| {
                    // Short of room, this gives way before the title does,
                    // down to its least width, and keeps its end, which is
                    // what tells two files apart. The × never gives way.
                    div()
                        .debug_selector(|| format!("tab-hint-{ix}"))
                        .map(|el| {
                            if side {
                                el.min_w(relative(HINT_SHARE))
                            } else {
                                el.min_w(px(TOP_MAX_WIDTH * HINT_SHARE))
                            }
                        })
                        .flex_shrink(1000.)
                        .text_xs()
                        .text_color(theme::faint())
                        .truncate()
                        .text_ellipsis_start()
                        .child(detail)
                }))
                .child(
                    div()
                        .id(("close-tab", ix))
                        .debug_selector(|| format!("close-tab-{ix}"))
                        .group("tab-close")
                        .flex_none()
                        .size(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .hover(|s| s.bg(theme::selected()))
                        // Unsaved: a dot that turns into × on hover. Both
                        // are always laid out, one over the other, and
                        // hover only changes which is visible. GPUI works
                        // hover out separately to prepare and to paint, so
                        // an × that hover showed could be painted
                        // unprepared when the tab slides under the mouse,
                        // which aborts the app.
                        .when(dirty, |el| {
                            let layer = || {
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                            };
                            el.relative()
                                .child(
                                    layer()
                                        .group_hover(group.clone(), |s| s.invisible())
                                        .child(unsaved_dot()),
                                )
                                .child(
                                    layer()
                                        .invisible()
                                        .group_hover(group.clone(), |s| s.visible())
                                        .child(close_icon()),
                                )
                        })
                        .when(!dirty && !is_active, |el| {
                            el.invisible().group_hover(group.clone(), |s| s.visible())
                        })
                        .when(!dirty, |el| el.child(close_icon()))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(&close_path, &close_item, window, cx)
                        })),
                );
            elements.push(element.into_any_element());
        }
        elements
    }

    /// The room after a pane's tabs: one of the other pane's dropped here
    /// goes last.
    fn after_tabs(&self, pane: Side, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id(("after-tabs", pane as usize))
            .debug_selector(move || format!("after-tabs-{pane:?}"))
            .drag_over::<DraggedTab>(|style, _, _, _| style.bg(theme::selected()))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.drop_tab(dragged, DropOnto::End(pane), window, cx)
            }))
    }

    /// Makes `button` show two tabs side by side, as Cmd-\ does. With two
    /// panes there's one for each, which sends the tab shown there to the
    /// other.
    fn split_button(
        button: gpui::Stateful<gpui::Div>,
        pane: Option<Side>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let what = match pane {
            None => "Show two tabs side by side",
            Some(_) => "Move tab to the other side",
        };
        button
            .tooltip(move |window, cx| {
                let tip = format!("{what} ({})", shortcut("\\"));
                gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(pane) = pane {
                    this.focus_pane(pane, window, cx);
                }
                this.send_tab_across(window, cx)
            }))
    }

    /// The tabs across the top of the worktree at `path`: all of them, or
    /// with two panes, one's.
    pub(super) fn render_tab_bar(
        &self,
        path: &Path,
        pane: Option<Side>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut tabs = self.render_tabs(path, pane.unwrap_or(Side::Left), false, cx);
        if let Some(pane) = pane {
            let after = self
                .after_tabs(pane, cx)
                .flex_1()
                .h_full()
                .on_any_mouse_down(cx.listener(move |this, _, window, cx| {
                    this.focus_pane(pane, window, cx);
                    window.prevent_default();
                }));
            tabs.push(after.into_any_element());
        }
        let new_terminal_path = path.to_path_buf();
        let place = pane.map_or(Place::Here, Place::In);
        let session = self.sessions.get(path);
        let tab_scroll = session
            .map(|s| match pane {
                Some(Side::Right) => s.tab_scroll.right.clone(),
                _ => s.tab_scroll.left.clone(),
            })
            .unwrap_or_default();
        let button = |id: &'static str, icon: Icon| {
            div()
                .id(id)
                .debug_selector(|| id.into())
                .group(id)
                .flex_none()
                .h_full()
                .flex()
                .items_center()
                .px_2()
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover()))
                .child(
                    icon.view(theme::muted())
                        .group_hover(id, |s| s.text_color(theme::text())),
                )
        };
        div()
            .h(px(34.))
            .flex_none()
            .flex()
            .bg(theme::sidebar_bg())
            .border_t_1()
            .border_b_1()
            .border_color(theme::border())
            .text_sm()
            .child(
                div()
                    .id("tabs")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .overflow_x_scroll()
                    .track_scroll(&tab_scroll)
                    .children(tabs),
            )
            // For all the tabs, so once, at the end.
            .when(pane != Some(Side::Left), |el| {
                el.child(
                    button("tabs-to-side", Icon::List)
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new("Show tabs in the sidebar")
                                .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.show_side_tabs(true, cx))),
                )
            })
            // With no tabs there's nothing to split.
            .when(session.is_some_and(|s| !s.items.is_empty()), |el| {
                let id = match pane {
                    Some(Side::Left) => "split-left",
                    _ => "split",
                };
                el.child(Self::split_button(button(id, Icon::Columns2), pane, cx))
            })
            .child(
                button(
                    match pane {
                        Some(Side::Left) => "new-terminal-left",
                        _ => "new-terminal",
                    },
                    Icon::Plus,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_terminal_in(&new_terminal_path, place, window, cx)
                })),
            )
            .into_any_element()
    }

    /// The selected worktree's tabs, in the lower part of the left sidebar.
    pub(super) fn render_side_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let path = self.selected.clone();
        let mut tabs = path
            .as_ref()
            .map(|path| self.render_tabs(path, Side::Left, true, cx))
            .unwrap_or_default();
        let session = path.as_ref().and_then(|path| self.sessions.get(path));
        let tab_scroll = session
            .map(|s| s.tab_scroll.list.clone())
            .unwrap_or_default();
        if let Some(path) = path
            .as_ref()
            .filter(|_| session.is_some_and(|s| s.split.is_some()))
        {
            // One row in the list, as `Session::reveal_tab` counts on.
            let line = self
                .after_tabs(Side::Left, cx)
                .h(px(11.))
                .w_full()
                .flex()
                .items_center()
                .child(div().w_full().h(px(1.)).bg(theme::border()));
            tabs.push(line.into_any_element());
            tabs.extend(self.render_tabs(path, Side::Right, true, cx));
            let after = self.after_tabs(Side::Right, cx).h(px(30.)).w_full();
            tabs.push(after.into_any_element());
        }
        let hint = match &path {
            None => Some("No worktree selected."),
            Some(_) => tabs.is_empty().then_some("No tabs open."),
        };
        div()
            .debug_selector(|| "side-tabs".into())
            .flex_none()
            .h(px(SIDE_HEIGHT))
            .max_h(relative(SIDE_SHARE))
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(theme::border())
            .text_sm()
            .child(
                div()
                    .h(px(38.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::muted())
                            .child("TABS"),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .gap_1()
                            .child(
                                icon_button("tabs-to-top", Icon::PanelTop, None)
                                    .debug_selector(|| "tabs-to-top".into())
                                    .tooltip(|window, cx| {
                                        gpui_component::tooltip::Tooltip::new(
                                            "Show tabs across the top",
                                        )
                                        .build(window, cx)
                                    })
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.show_side_tabs(false, cx)
                                        }),
                                    ),
                            )
                            .children(session.filter(|s| !s.items.is_empty()).map(|s| {
                                let button = icon_button("split", Icon::Columns2, None)
                                    .debug_selector(|| "split".into());
                                let pane = s.split.map(|_| s.side_of(s.active));
                                Self::split_button(button, pane, cx)
                            }))
                            .children(path.map(|path| {
                                icon_button("new-terminal", Icon::Plus, None)
                                    .debug_selector(|| "new-terminal".into())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_terminal(&path, window, cx)
                                    }))
                            })),
                    ),
            )
            .children(hint.map(|hint| sidebar_hint(hint).pt_0()))
            .child(
                div()
                    .id("side-tabs-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&tab_scroll)
                    .px_2()
                    .pb_2()
                    .children(tabs),
            )
            .into_any_element()
    }
}
