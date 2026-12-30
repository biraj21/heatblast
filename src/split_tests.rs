//! Two tabs side by side: the rules of the split, and the real window with
//! its real keys and mouse.

use gpui::{Bounds, Modifiers, Pixels, Point, point, size};

use super::super::split::{Split, sound_share};
use super::*;
use crate::saved_terminals::SavedSplit;

const CMD: &str = if cfg!(target_os = "macos") {
    "cmd"
} else {
    "ctrl-shift"
};

/// Which tab is which, however they're moved.
fn ids(session: &Session) -> Vec<gpui::EntityId> {
    session
        .items
        .iter()
        .map(|item| match item {
            Item::Editor(editor) => editor.entity_id(),
            Item::Terminal { view, .. } => view.entity_id(),
            Item::Local | Item::Since => unreachable!("only tabs with an id"),
        })
        .collect()
}

/// Every way tabs change, thousands of times in random order: none is lost
/// or doubled, the panes always fit the list, and nothing changes what a
/// pane shows but what's done to that pane.
#[gpui::test]
async fn no_tab_is_lost_however_they_are_moved(cx: &mut TestAppContext) {
    let (dir, _) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let mut spare: Vec<Item> = workspace.update_in(&mut cx, |_, window, cx| {
        (0..9)
            .map(|n| {
                let path = dir.path().join(format!("{n}.txt"));
                Item::Editor(cx.new(|cx| FileEditor::new(path, window, cx)))
            })
            .collect()
    });
    let mut session = Session::new();
    // A small generator, so a failure is the same one every time.
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below.max(1) as u64) as usize
    };
    let mut splits = 0;
    for step in 0..20_000 {
        let before = ids(&session);
        let shown = |s: &Session, side| s.shown_in(side).map(|ix| ids(s)[ix]);
        let was = (
            shown(&session, Side::Left),
            shown(&session, Side::Right),
            session.split.is_some(),
        );
        let len = session.items.len();
        let ix = random(len);
        let side = [Side::Left, Side::Right][random(2)];
        let action = random(8);
        let mut expected: BTreeSet<_> = before.iter().copied().collect();
        // The tab each action is about, whose pane may show another after.
        let mut about = before.get(ix).copied();
        match action {
            0 | 1 => {
                if let Some(item) = spare.pop() {
                    let Item::Editor(editor) = &item else {
                        unreachable!()
                    };
                    expected.insert(editor.entity_id());
                    about = Some(editor.entity_id());
                    let ix = match random(3) {
                        0 => session.insert(item),
                        1 => session.insert_in(side, item),
                        _ => session.insert_beside(item),
                    };
                    assert_eq!(session.active, ix, "step {step}: a new tab is shown");
                }
            }
            2 => {
                if let Some(item) = session.remove(ix) {
                    expected.remove(&about.unwrap());
                    spare.push(item);
                }
            }
            3 => session.move_item(ix, random(len)),
            4 => session.move_to_end(ix, side),
            5 | 6 => {
                let can = session.can_send(ix, side);
                assert_eq!(session.send(ix, side), can);
                if can {
                    assert_eq!(ids(&session)[session.active], about.unwrap());
                }
            }
            _ => session.show(ix),
        }
        assert!(session.is_sound(), "step {step}, action {action}");
        let after = ids(&session);
        assert_eq!(after.len(), expected.len(), "step {step}: none twice");
        assert_eq!(after.iter().copied().collect::<BTreeSet<_>>(), expected);
        // The others keep their order.
        let others = |ids: &[gpui::EntityId]| -> Vec<_> {
            ids.iter()
                .copied()
                .filter(|id| Some(*id) != about)
                .collect()
        };
        assert_eq!(others(&before), others(&after), "step {step}");
        // What a pane shows changes only for the tab it's about: that one
        // comes to be shown, or stops being.
        let now = [shown(&session, Side::Left), shown(&session, Side::Right)];
        if was.2 && session.split.is_some() {
            splits += 1;
            for (was, now) in [was.0, was.1].into_iter().zip(now) {
                assert!(
                    was == now || was == about || now == about,
                    "step {step}, action {action}: a pane shows another tab"
                );
            }
        }
    }
    assert!(splits > 1_000, "mostly tried with two panes: {splits}");
}

#[test]
fn a_split_fits_any_width() {
    let mut session = Session::new();
    session.items = vec![Item::Local, Item::Since];
    assert!(session.send(1, Side::Right));
    assert_eq!(session.split.map(|s| s.share), Some(Split::EVEN));
    for share in [f32::NAN, f32::INFINITY, -1., 0., 0.3, 1., 7.] {
        assert!((0.05..=0.95).contains(&sound_share(share)), "{share}");
    }
}

/// The window with its project loaded and its main worktree selected.
struct Opened {
    _dir: tempfile::TempDir,
    root: PathBuf,
    workspace: Entity<Workspace>,
    worktree: PathBuf,
    cx: VisualTestContext,
}

impl Opened {
    fn new(cx: &mut TestAppContext) -> Self {
        let (dir, root) = repo();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            fs::write(root.join(name), format!("text of {name}\n")).unwrap();
        }
        fs::write(root.join("one.md"), "# One\n\nalpha words\n").unwrap();
        fs::write(root.join("two.md"), "# Two\n\nomega words\n").unwrap();
        let (window, mut cx) = open(cx, dir.path().join("config.json"));
        let workspace = window.root(&mut cx).unwrap();
        let worktree = load_project_and_saves(&workspace, &root, &mut cx);
        cx.simulate_resize(size(px(1280.), px(800.)));
        workspace.update_in(&mut cx, |w, window, cx| {
            window.activate_window();
            w.select(worktree.clone(), window, cx)
        });
        cx.run_until_parked();
        Self {
            _dir: dir,
            root,
            workspace,
            worktree,
            cx,
        }
    }

    fn act(
        &mut self,
        act: impl FnOnce(&mut Workspace, &Path, &mut Window, &mut Context<Workspace>),
    ) {
        let worktree = self.worktree.clone();
        self.workspace
            .update_in(&mut self.cx, |w, window, cx| act(w, &worktree, window, cx));
        self.cx.run_until_parked();
    }

    fn open_files(&mut self, names: &[&str]) {
        self.act(|w, worktree, window, cx| {
            for name in names {
                w.open_file(worktree, Path::new(name), window, cx);
            }
        });
    }

    fn open_terminal(&mut self) -> Entity<TerminalView> {
        let before = selected_terminals(&self.workspace, &mut self.cx).len();
        self.act(|w, worktree, window, cx| w.open_terminal(worktree, window, cx));
        self.terminals(before + 1);
        self.active_terminal()
    }

    /// Waits for this many terminals to be open.
    fn terminals(&mut self, count: usize) -> Vec<Entity<TerminalView>> {
        let workspace = self.workspace.clone();
        wait_for(&mut self.cx, "the terminals", |cx| {
            selected_terminals(&workspace, cx).len() == count
        });
        selected_terminals(&self.workspace, &mut self.cx)
    }

    fn active_terminal(&mut self) -> Entity<TerminalView> {
        self.workspace.read_with(&self.cx, |w, _| {
            match w.sessions[&self.worktree].active_item() {
                Some(Item::Terminal { view, .. }) => view.clone(),
                _ => panic!("no terminal has the keyboard"),
            }
        })
    }

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(&keys.replace("CMD", CMD));
        self.cx.run_until_parked();
    }

    /// The tabs as a picture, such as `a* | T b!`: a line between the panes,
    /// `*` for the one with the keyboard and `!` for the other one shown.
    fn tabs(&mut self) -> String {
        self.cx.run_until_parked();
        self.workspace.read_with(&self.cx, |w, cx| {
            let session = &w.sessions[&self.worktree];
            assert!(session.is_sound());
            let mut out = Vec::new();
            for (ix, item) in session.items.iter().enumerate() {
                if session.split.is_some_and(|split| split.start == ix) {
                    out.push("|".to_string());
                }
                let name = match item {
                    Item::Terminal { .. } => "T".to_string(),
                    Item::Editor(editor) => {
                        editor.read(cx).name().trim_end_matches(".txt").to_string()
                    }
                    Item::Local => "Changes".into(),
                    Item::Since => "Since".into(),
                };
                let mark = if ix == session.active {
                    "*"
                } else if session.is_shown(ix) {
                    "!"
                } else {
                    ""
                };
                out.push(format!("{name}{mark}"));
            }
            out.join(" ")
        })
    }

    /// Whether the keyboard is where the picture says it is.
    fn keyboard_is_on_the_shown_tab(&mut self) -> bool {
        self.workspace.update_in(&mut self.cx, |w, window, cx| {
            w.fallback_focus(cx).contains_focused(window, cx)
        })
    }

    fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        self.cx.run_until_parked();
        self.cx.debug_bounds(selector).expect(selector)
    }

    fn click(&mut self, at: Point<Pixels>) {
        self.cx.simulate_mouse_move(at, None, Modifiers::none());
        self.cx.simulate_click(at, Modifiers::none());
        self.cx.run_until_parked();
    }

    /// Presses the tab and moves the mouse to `to`, without letting go.
    fn drag(&mut self, tab: &'static str, to: Point<Pixels>) {
        let from = self.bounds(tab).center();
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        let away = from + point(px(6.), px(6.));
        self.cx.simulate_mouse_move(away, MouseButton::Left, none);
        // Twice, as what takes the tab is drawn once the drag has begun.
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.run_until_parked();
    }

    /// Presses at `from` and moves to `to`, and lets go there if `let_go`,
    /// all before the next frame is drawn.
    fn flick(&mut self, from: Point<Pixels>, to: Point<Pixels>, moves: usize, let_go: bool) {
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        self.cx.update(|window, cx| {
            for step in 1..=moves {
                let event = gpui::MouseMoveEvent {
                    position: from + (to - from) * (step as f32 / moves as f32),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: none,
                };
                window.dispatch_event(gpui::PlatformInput::MouseMove(event), cx);
            }
            if let_go {
                let event = gpui::MouseUpEvent {
                    position: to,
                    button: MouseButton::Left,
                    modifiers: none,
                    click_count: 1,
                };
                window.dispatch_event(gpui::PlatformInput::MouseUp(event), cx);
            }
        });
        self.cx.run_until_parked();
    }

    fn drop_at(&mut self, to: Point<Pixels>) {
        self.cx
            .simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        self.cx.run_until_parked();
        assert!(
            self.workspace
                .read_with(&self.cx, |w, _| w.tab_drag.is_none()),
            "the drag is over"
        );
    }

    /// A place over the content: a share of the centre's width, half down.
    fn content(&mut self, x: f32) -> Point<Pixels> {
        let (left, right) = self.workspace.read_with(&self.cx, |w, _| {
            let layout = w.config.layout;
            shown_widths(layout.left, layout.right, 1280., w.centre_min_width())
        });
        point(px(left + (1280. - left - right) * x), px(400.))
    }
}

/// Cmd-\ with one terminal open: another starts beside it, however often
/// it's pressed meanwhile. Both are on screen, so both keep drawing, and
/// each gets its own keys. Pressed again, it's one pane with both tabs.
#[gpui::test]
async fn a_lone_terminal_gets_another_beside_it(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    // With nothing open there's nothing to split.
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "");
    let first = t.open_terminal();
    assert_eq!(t.tabs(), "T*");
    t.keys("CMD-\\ CMD-\\ CMD-\\");
    let both = t.terminals(2);
    assert_eq!(t.tabs(), "T! | T*");
    assert!(both[0] == first && t.keyboard_is_on_the_shown_tab());
    let shown = t.workspace.read_with(&t.cx, |w, _| w.shown_terminals());
    assert_eq!(shown, both, "both count as on screen");

    // Wide enough for both to have been given a grid of their own.
    for terminal in &both {
        let (cols, _) = terminal.read_with(&t.cx, |t, _| t.grid_size());
        assert!((40..50).contains(&cols), "{cols} columns");
    }
    let screens = |t: &mut Opened| [screen(&both[0], &mut t.cx), screen(&both[1], &mut t.cx)];
    let types = |t: &mut Opened, text: &str, ix: usize| {
        wait_for(&mut t.cx, "the prompts", |cx| {
            both.iter()
                .all(|t| t.read_with(cx, |t, _| t.is_ready_for_input()))
        });
        t.cx.simulate_input(text);
        let shown = |cx: &mut VisualTestContext| screen(&both[ix], cx).contains(text);
        wait_for(&mut t.cx, "what was typed", shown);
    };
    types(&mut t, "right-one", 1);
    t.keys("CMD-alt-left");
    assert_eq!(t.tabs(), "T* | T!");
    types(&mut t, "left-one", 0);
    let [left, right] = screens(&mut t);
    assert!(!left.contains("right-one") && !right.contains("left-one"));
    t.keys("CMD-alt-left");
    assert_eq!(t.tabs(), "T* | T!", "already there");
    t.keys("CMD-alt-right CMD-\\");
    assert_eq!(t.tabs(), "T T*");
    // One pane: nothing to move to.
    t.keys("CMD-alt-left");
    assert_eq!(t.tabs(), "T T*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// The button beside + does what Cmd-\ does, for the row it's in, wherever
/// the keyboard is. With the tabs in the sidebar it's in their heading.
#[gpui::test]
async fn the_split_button_splits_and_joins(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.cx.run_until_parked();
    assert!(t.cx.debug_bounds("split").is_none(), "nothing to split");
    let press = |t: &mut Opened, button: &'static str| {
        let at = t.bounds(button).center();
        t.click(at);
        assert!(t.keyboard_is_on_the_shown_tab());
        t.tabs()
    };
    t.open_files(&["a.txt", "b.txt"]);
    let [list, split, plus] = ["tabs-to-side", "split", "new-terminal"].map(|b| t.bounds(b));
    assert!(list.right() <= split.left() && split.right() <= plus.left());
    assert_eq!(press(&mut t, "split"), "a! | b*");
    assert_eq!(press(&mut t, "split"), "a b*");
    assert_eq!(press(&mut t, "split"), "a! | b*");
    assert_eq!(press(&mut t, "split-left"), "a* b", "the left one's tab");
    t.open_files(&["c.txt"]);
    assert_eq!(press(&mut t, "split"), "a b! | c*");
    assert_eq!(press(&mut t, "split-left"), "a! | c b*");
    t.act(|w, _, _, cx| w.show_side_tabs(true, cx));
    assert_eq!(press(&mut t, "split"), "a b* | c!", "the one used last");
    assert_eq!(press(&mut t, "split"), "a! | c b*");
}

/// With one terminal open the button starts another beside it.
#[gpui::test]
async fn the_split_button_starts_a_terminal_beside_a_lone_one(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    let at = t.bounds("split").center();
    t.click(at);
    t.terminals(2);
    assert_eq!(t.tabs(), "T! | T*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// A file or diff opens where one is shown already, not over the agent,
/// even with the keyboard in the agent's terminal.
#[gpui::test]
async fn files_open_beside_the_agent(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    t.open_files(&["a.txt"]);
    assert_eq!(t.tabs(), "T a*", "as ever with one pane");
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "T! | a*");
    t.keys("CMD-alt-left");
    t.open_files(&["b.txt"]);
    assert_eq!(t.tabs(), "T! | a b*");
    t.keys("CMD-alt-left");
    t.act(|w, path, window, cx| w.open_review(path, Review::Local, None, window, cx));
    assert_eq!(t.tabs(), "T! | a b Changes*");
    assert!(
        t.workspace
            .read_with(&t.cx, |w, _| w.diff_on_screen(&t.worktree))
    );
    // One that's open is shown where it is, and a terminal goes to the pane
    // used last.
    t.keys("CMD-alt-left");
    t.open_files(&["a.txt"]);
    assert_eq!(t.tabs(), "T! | a* b Changes");
    t.keys("CMD-alt-left");
    t.open_terminal();
    assert_eq!(t.tabs(), "T T* | a! b Changes");
    // A pane's + opens one there, wherever the keyboard is.
    let plus = t.bounds("new-terminal").center();
    t.click(plus);
    t.terminals(3);
    assert_eq!(t.tabs(), "T T! | a T* b Changes");
    // Through both rows, left to right.
    t.keys("CMD-1");
    assert_eq!(t.tabs(), "T* T | a T! b Changes");
    t.keys("ctrl-tab ctrl-tab");
    assert_eq!(t.tabs(), "T T! | a* T b Changes");
    t.keys("CMD-9");
    assert_eq!(t.tabs(), "T T! | a T b Changes*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// A press anywhere in a pane makes it the one used last: in a file, in the
/// diff, or on a file's header, which blocks the mouse for what's under it.
/// Cmd-W then closes that pane's tab, and the pane with its last one.
#[gpui::test]
async fn a_click_in_a_pane_gives_it_the_keyboard(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    let terminal = t.open_terminal();
    t.act(|w, path, window, cx| w.open_review(path, Review::Local, None, window, cx));
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "T! | Changes*");
    let workspace = t.workspace.clone();
    let worktree = t.worktree.clone();
    wait_for(&mut t.cx, "the diff", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&worktree].local.load != Load::Never)
    });
    let (left, right) = (t.bounds("pane-Left"), t.bounds("pane-Right"));
    t.click(left.center());
    assert_eq!(t.tabs(), "T* | Changes!");
    assert!(terminal.update_in(&mut t.cx, |t, window, cx| {
        t.focus_handle(cx).is_focused(window)
    }));
    let header = t.bounds("diff-header-a.txt");
    assert!(right.contains(&header.origin) && header.right() <= right.right());
    t.click(point(header.left() + px(60.), header.center().y));
    assert_eq!(t.tabs(), "T! | Changes*");
    assert!(!terminal.update_in(&mut t.cx, |t, window, cx| {
        t.focus_handle(cx).is_focused(window)
    }));
    t.click(left.center());
    t.click(right.bottom_right() - point(px(40.), px(40.)));
    assert_eq!(t.tabs(), "T! | Changes*");

    t.keys("CMD-w");
    assert_eq!(t.tabs(), "T*");
    assert!(t.keyboard_is_on_the_shown_tab());
    assert!(t.cx.debug_bounds("pane-Left").is_none(), "one pane again");
}

/// What happens in the other pane by itself leaves the keyboard alone, and
/// what gets the keyboard without a click is known to have it.
#[gpui::test]
async fn the_keyboard_stays_where_you_type(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    let first = t.open_terminal();
    t.keys("CMD-\\");
    let both = t.terminals(2);
    t.keys("CMD-alt-left");
    t.open_files(&["a.txt"]);
    assert_eq!(t.tabs(), "T a* | T!");
    // A shell ends in the pane without the keyboard: the pane goes.
    both[1].update(&mut t.cx, |_, cx| cx.emit(TerminalEvent::Exited));
    assert_eq!(t.tabs(), "T a*");
    assert!(t.keyboard_is_on_the_shown_tab());

    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "T! | a*");
    // A file dropped on the terminal gives it the keyboard, with no press
    // there: it's the pane used last from then on.
    first.update_in(&mut t.cx, |terminal, window, cx| {
        terminal.drop_paths(&[PathBuf::from("/tmp/x")], window, cx)
    });
    assert_eq!(t.tabs(), "T* | a!");
    t.keys("CMD-alt-right");
    assert_eq!(t.tabs(), "T! | a*");
    // Closing the other pane's shown tab with its × leaves you typing.
    t.open_files(&["b.txt"]);
    t.keys("CMD-alt-left");
    assert_eq!(t.tabs(), "T* | a b!");
    let close = t.bounds("close-tab-2").center();
    t.click(close);
    assert_eq!(t.tabs(), "T* | a!");
    assert!(t.keyboard_is_on_the_shown_tab());
    // In a sidebar, the keyboard is in neither: the last one used stays.
    t.keys("CMD-alt-left");
    let shift = if cfg!(target_os = "macos") {
        "cmd-shift-e"
    } else {
        "ctrl-shift-e"
    };
    t.keys(shift);
    assert_eq!(t.tabs(), "T* | a!");
    assert!(!t.keyboard_is_on_the_shown_tab());
}

/// Unsaved edits and running programs are asked about in either pane.
#[gpui::test]
async fn both_panes_are_asked_about_before_anything_is_lost(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt", "b.txt"]);
    t.keys("x CMD-\\");
    assert_eq!(t.tabs(), "a! | b*");
    t.keys("CMD-alt-left");
    assert_eq!(t.tabs(), "a* | b!");
    let dirty = |t: &Opened| {
        t.workspace
            .read_with(&t.cx, |w, cx| w.dirty_in(|_| true, cx).len())
    };
    assert_eq!(dirty(&t), 1, "the edit is in the pane without the keyboard");
    t.act(|w, _, window, cx| assert!(!w.confirm_quit(window, cx)));
    assert!(t.cx.has_pending_prompt());
    t.cx.simulate_prompt_answer("Cancel");
    t.cx.run_until_parked();
    // Its × asks too, and Cancel leaves both panes as they were.
    let close = t.bounds("close-tab-1").center();
    t.click(close);
    assert!(t.cx.has_pending_prompt());
    t.cx.simulate_prompt_answer("Cancel");
    assert_eq!(t.tabs(), "a* | b!");
    assert!(t.keyboard_is_on_the_shown_tab());
    assert_eq!(dirty(&t), 1);
    // Split, moved and put back together, the edit is still there.
    t.keys("CMD-alt-right CMD-\\ CMD-\\ CMD-\\");
    assert_eq!((t.tabs().as_str(), dirty(&t)), ("a b*", 1));
    assert_eq!(
        fs::read_to_string(t.root.join("b.txt")).unwrap(),
        "text of b.txt\n"
    );
}

/// A tab dragged over the content: the half it would take is highlighted at
/// either side, and nothing changes in the middle or after Esc, which the
/// terminal never hears.
#[gpui::test]
async fn a_tab_dragged_to_a_side_splits(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    // The only tab has nothing to be beside.
    t.open_files(&["a.txt"]);
    let right = t.content(0.9);
    t.drag("tab-0", right);
    assert!(t.cx.debug_bounds("tab-drop-highlight").is_none());
    t.drop_at(right);
    assert_eq!(t.tabs(), "a*");
    t.open_files(&["b.txt", "c.txt"]);
    let middle = t.content(0.5);
    t.drag("tab-0", middle);
    assert!(t.cx.debug_bounds("tab-drop-highlight").is_none());
    t.drop_at(middle);
    assert_eq!(t.tabs(), "a b c*");
    assert!(
        t.keyboard_is_on_the_shown_tab(),
        "back from the tab pressed"
    );

    // Dragged there and back out: highlighted only while it's there.
    t.drag("tab-0", right);
    let half = t.bounds("tab-drop-highlight");
    let centre = t.content(1.).x - t.content(0.).x;
    assert!((half.size.width - centre / 2.).abs() < px(1.), "{half:?}");
    assert_eq!(half.right(), t.content(1.).x);
    let above = t.bounds("tab-2").center();
    t.cx.simulate_mouse_move(above, MouseButton::Left, Modifiers::none());
    assert!(t.cx.debug_bounds("tab-drop-highlight").is_none());
    t.cx.simulate_mouse_move(right, MouseButton::Left, Modifiers::none());
    t.keys("escape");
    assert!(!t.cx.update(|_, cx| cx.has_active_drag()));
    t.drop_at(right);
    assert_eq!(t.tabs(), "a b c*");
    assert!(t.keyboard_is_on_the_shown_tab());

    t.drag("tab-0", right);
    t.drop_at(right);
    assert_eq!(t.tabs(), "b c! | a*");
    assert!(t.keyboard_is_on_the_shown_tab());
    // Onto the other pane, all of which is highlighted: it joins it. Over
    // its own, nothing would change.
    let left = t.content(0.2);
    t.drag("tab-0", left);
    assert!(t.cx.debug_bounds("tab-drop-highlight").is_none());
    let far = t.content(0.6);
    t.cx.simulate_mouse_move(far, MouseButton::Left, Modifiers::none());
    assert_eq!(t.bounds("tab-drop-highlight"), t.bounds("pane-Right"));
    t.drop_at(far);
    assert_eq!(t.tabs(), "c! | a b*");
    // The last one of a pane: the pane goes with it.
    t.drag("tab-0", far);
    t.drop_at(far);
    assert_eq!(t.tabs(), "c* a b");
    // And to the left.
    t.drag("tab-2", left);
    t.drop_at(left);
    assert_eq!(t.tabs(), "b* | c! a");
}

/// Tabs dragged between the rows, and between the two parts of the
/// sidebar's list: onto a tab, or after the last one.
#[gpui::test]
async fn tabs_are_dragged_between_panes(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt", "b.txt", "c.txt", "d.txt"]);
    t.act(|w, path, window, cx| w.activate(path, 2, window, cx));
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "a b d! | c*");
    let onto = t.bounds("tab-3").center();
    t.drag("tab-0", onto);
    t.drop_at(onto);
    assert_eq!(t.tabs(), "b d! | a* c");
    let end = t.bounds("after-tabs-Left").center();
    t.drag("tab-2", end);
    t.drop_at(end);
    assert_eq!(t.tabs(), "b d a* | c!");
    // Within a pane it's only reordered.
    let first = t.bounds("tab-0").center();
    t.drag("tab-1", first);
    t.drop_at(first);
    assert_eq!(t.tabs(), "d b a* | c!");
    assert!(t.keyboard_is_on_the_shown_tab());

    t.act(|w, _, _, cx| w.show_side_tabs(true, cx));
    let (last, line, next) = (
        t.bounds("tab-2"),
        t.bounds("after-tabs-Left"),
        t.bounds("tab-3"),
    );
    assert!(last.bottom() <= line.top() && line.bottom() <= next.top());
    assert_eq!(last.left(), next.left(), "one list");
    let end = t.bounds("after-tabs-Right").center();
    t.drag("tab-0", end);
    t.drop_at(end);
    assert_eq!(t.tabs(), "b a! | c d*");
    let line = t.bounds("after-tabs-Left").center();
    t.drag("tab-2", line);
    t.drop_at(line);
    assert_eq!(t.tabs(), "b a c* | d!");
    // Over the content from the list too.
    let right = t.content(0.9);
    t.drag("tab-0", right);
    t.drop_at(right);
    assert_eq!(t.tabs(), "a c! | d b*");
}

/// The line between the panes is dragged, within what both need, and the
/// sidebars give way before a pane does.
#[gpui::test]
async fn the_panes_are_resized_and_fit_small_windows(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    t.keys("CMD-\\");
    let both = t.terminals(2);
    let widths = |t: &mut Opened| {
        let (left, right) = (t.bounds("pane-Left"), t.bounds("pane-Right"));
        assert_eq!(left.right() + px(1.), right.left());
        assert_eq!(
            t.bounds("tab-row-divider").center().x,
            t.bounds("pane-divider").center().x
        );
        (left.size.width / px(1.), right.size.width / px(1.))
    };
    let (left, right) = widths(&mut t);
    assert!((left - right).abs() <= 1., "even to begin with");
    let line = t.bounds("pane-divider").center();
    let none = Modifiers::none();
    let drag = |t: &mut Opened, from: Point<Pixels>, by: f32| {
        let to = from + point(px(by), px(0.));
        t.cx.simulate_mouse_down(from, MouseButton::Left, none);
        for step in [0.5, 1., 1.] {
            let at = from + point(px(by * step), px(0.));
            t.cx.simulate_mouse_move(at, MouseButton::Left, none);
        }
        t.cx.simulate_mouse_up(to, MouseButton::Left, none);
        t.cx.run_until_parked();
    };
    drag(&mut t, line, 40.);
    let (wider, _) = widths(&mut t);
    assert!((wider - left - 40.).abs() <= 1.5, "{left} to {wider}");
    // The press was the line's: the keyboard is where it was.
    assert_eq!(t.tabs(), "T! | T*");
    assert!(t.keyboard_is_on_the_shown_tab());
    let line = t.bounds("pane-divider").center();
    drag(&mut t, line, 900.);
    assert_eq!(widths(&mut t).1, 320.);
    let line = t.bounds("pane-divider").center();
    drag(&mut t, line, -900.);
    assert_eq!(widths(&mut t).0, 320.);

    // The smallest window with both sidebars open: they're at their least,
    // and each terminal still has its 20 columns.
    t.cx.simulate_resize(size(px(720.), px(420.)));
    t.cx.run_until_parked();
    let (left, right) = widths(&mut t);
    assert!((left - right).abs() <= 1., "{left} {right}");
    assert_eq!(left + right + 1., 360.);
    for terminal in &both {
        // One more than the least with the narrower letters tests have.
        let (cols, _) = terminal.read_with(&t.cx, |t, _| t.grid_size());
        assert!((20..=21).contains(&cols), "{cols} columns");
    }
    // Wide again, everything has its width back.
    t.cx.simulate_resize(size(px(1280.), px(800.)));
    assert_eq!(widths(&mut t).0, 320.);
}

/// Each worktree keeps its own split, and closing one's tabs in the app's
/// other ways keeps it sound.
#[gpui::test]
async fn each_worktree_keeps_its_own_split(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    add_worktree(&t.root, "feat");
    let workspace = t.workspace.clone();
    workspace.update(&mut t.cx, |w, cx| w.refresh_all(cx));
    wait_for(&mut t.cx, "the worktree", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });
    t.open_files(&["a.txt", "b.txt"]);
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "a! | b*");
    let main = t.worktree.clone();
    let other = workspace.read_with(&t.cx, |w, _| w.projects[0].worktrees[1].entry.path.clone());
    t.act(|w, _, window, cx| w.select(other.clone(), window, cx));
    t.worktree = other;
    t.open_files(&["README.md"]);
    assert_eq!(t.tabs(), "README.md*");
    assert!(t.cx.debug_bounds("pane-Left").is_none());
    t.act(|w, _, window, cx| w.select(main.clone(), window, cx));
    t.worktree = main;
    assert_eq!(t.tabs(), "a! | b*");
    assert!(t.keyboard_is_on_the_shown_tab());
    t.act(|w, path, _, _| {
        let session = w.sessions.get_mut(path).unwrap();
        session.retain(|_| false);
        assert!(session.is_sound() && session.items.is_empty());
    });
}

/// A press where nothing in the pane takes it, such as the margin beside the
/// line or a file's bar, still gives that pane the keyboard: its tab is lit,
/// so what's typed has to go there.
#[gpui::test]
async fn a_press_at_a_panes_edge_gives_it_the_keyboard(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["one.md"]);
    t.open_terminal();
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "one.md! | T*");
    let (left, right) = (t.bounds("pane-Left"), t.bounds("pane-Right"));
    // Past what the divider takes, in the terminal's margin; then right
    // under its tabs; then a file's bar, and beside its text.
    let places = [
        (
            "bar",
            point(left.center().x, left.top() + px(8.)),
            "one.md* | T!",
        ),
        (
            "margin",
            point(right.left() + px(5.), right.center().y),
            "one.md! | T*",
        ),
        (
            "beside",
            point(left.left() + px(2.), left.center().y),
            "one.md* | T!",
        ),
        (
            "top",
            point(right.center().x, right.top() + px(1.)),
            "one.md! | T*",
        ),
    ];
    let mut lost = Vec::new();
    for (place, at, tabs) in places {
        t.click(at);
        assert_eq!(t.tabs(), tabs, "{place}");
        if !t.keyboard_is_on_the_shown_tab() {
            lost.push(place);
        }
    }
    assert!(lost.is_empty(), "the keyboard went nowhere: {lost:?}");
    // So does the empty part of its row of tabs.
    let beside_tabs = t.bounds("after-tabs-Left").center();
    t.click(beside_tabs);
    assert_eq!(t.tabs(), "one.md* | T!");
    assert!(t.keyboard_is_on_the_shown_tab());
    // With one pane too.
    t.keys("CMD-alt-right CMD-w");
    t.click(point(left.center().x, left.top() + px(8.)));
    assert_eq!(t.tabs(), "one.md*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// A terminal's find bar keeps its width and corner, and in a side too
/// narrow for it is as wide as that allows, so what's typed is in view.
#[gpui::test]
async fn the_find_bar_fits_its_side(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    let find = if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-shift-f"
    };
    t.keys(find);
    let (bar, right) = (t.bounds("terminal-find"), t.content(1.).x);
    assert_eq!((bar.size.width, right - bar.right()), (px(320.), px(16.)));
    t.keys("escape");
    t.keys("CMD-\\");
    t.terminals(2);
    t.keys(find);
    for (width, height) in [(1280., 800.), (1100., 700.), (720., 420.)] {
        t.cx.simulate_resize(size(px(width), px(height)));
        let (bar, pane) = (t.bounds("terminal-find"), t.bounds("pane-Right"));
        assert!(
            bar.left() > pane.left() && pane.right() - bar.right() == px(16.),
            "{bar:?} in {pane:?}"
        );
        assert!(bar.size.width == px(320.) || pane.size.width < px(345.));
    }
}

/// When a side closes with its last tab, the other's row takes its place:
/// the tab shown is in view there, however many there are.
#[gpui::test]
async fn closing_a_side_keeps_the_shown_tab_in_view(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    let names: Vec<String> = (0..14).map(|n| format!("long-name-{n}.txt")).collect();
    for name in &names {
        fs::write(t.root.join(name), "text\n").unwrap();
    }
    t.open_files(&["a.txt"]);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    t.open_files(&names);
    t.act(|w, path, window, cx| w.activate(path, 0, window, cx));
    // The first tab to a side of its own, on the left.
    let left = t.content(0.1);
    t.drag("tab-0", left);
    t.drop_at(left);
    t.act(|w, path, window, cx| w.activate(path, 14, window, cx));
    assert!(t.tabs().starts_with("a! | long-name-0 "));
    assert!(t.tabs().ends_with("long-name-13*"));
    let close = t.bounds("close-tab-0").center();
    t.click(close);
    assert!(t.tabs().ends_with("long-name-13*") && !t.tabs().contains('|'));
    let (tab, row) = (t.bounds("tab-13"), t.content(1.).x);
    assert!(
        tab.right() <= row,
        "the tab ends at {:?}, the row at {row:?}",
        tab.right()
    );
}

/// Two rendered Markdown files side by side: a drag selects text in the one
/// it starts in, even if it ends over the other, and Copy takes that.
#[gpui::test]
async fn two_previews_share_the_window(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    for name in ["one.md", "two.md"] {
        t.open_files(&[name]);
        let editor =
            t.workspace
                .read_with(&t.cx, |w, _| match w.sessions[&t.worktree].active_item() {
                    Some(Item::Editor(editor)) => editor.clone(),
                    _ => panic!("{name} should open in a tab"),
                });
        wait_for(&mut t.cx, "the text", |cx| {
            editor.read_with(cx, |e, cx| e.text(cx)).is_some()
        });
        t.cx.dispatch_action(crate::editor::TogglePreview);
        t.cx.run_until_parked();
    }
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "one.md! | two.md*");
    // Under the file's name and buttons, from which nothing is selected.
    let top = t.bounds("markdown-preview").top();
    let below = |mut pane: Bounds<Pixels>| {
        assert!(pane.top() < top && top < pane.center().y, "{top}, {pane:?}");
        pane.size.height -= top - pane.top();
        pane.origin.y = top;
        pane
    };
    let left = below(t.bounds("pane-Left"));
    let right = below(t.bounds("pane-Right"));
    let copy = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    for (pane, across, words, tabs) in [
        (left, right, ("alpha", "omega"), "one.md* | two.md!"),
        (right, left, ("omega", "alpha"), "one.md! | two.md*"),
    ] {
        let none = Modifiers::none();
        let from = pane.origin + point(px(4.), px(4.));
        t.cx.simulate_mouse_down(from, MouseButton::Left, none);
        for y in (0..160).step_by(6) {
            let over = pane.origin + point(px(50.), px(y as f32));
            t.cx.simulate_mouse_move(over, MouseButton::Left, none);
        }
        let to = across.center();
        t.cx.simulate_mouse_move(to, MouseButton::Left, none);
        t.cx.simulate_mouse_up(to, MouseButton::Left, none);
        assert_eq!(t.tabs(), tabs, "the pane pressed");
        t.keys(copy);
        let text = t.cx.read_from_clipboard().and_then(|item| item.text());
        let text = text.unwrap_or_default();
        assert!(
            text.contains(words.0) && !text.contains(words.1),
            "{text:?}"
        );
    }
}

/// Esc while a tab is dragged ends the drag and isn't the terminal's, where
/// it would interrupt an agent. The next one is.
#[gpui::test]
async fn escape_ends_a_drag_and_spares_the_agent(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt"]);
    let terminal = t.open_terminal();
    wait_for(&mut t.cx, "the prompt", |cx| {
        terminal.read_with(cx, |t, _| t.is_ready_for_input())
    });
    // Shows what it's sent: Esc as ^[.
    t.cx.simulate_input("cat -v; exit");
    t.keys("enter");
    t.cx.simulate_input("ready");
    t.keys("enter");
    let count =
        |t: &mut Opened, text: &str| str::matches(&screen(&terminal, &mut t.cx), text).count();
    let twice = |t: &mut Opened, text: &str| {
        let started = Instant::now();
        while count(t, text) < 2 {
            assert!(started.elapsed() < Duration::from_secs(20), "no {text}");
            t.cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    twice(&mut t, "ready");

    let right = t.content(0.9);
    t.drag("tab-0", right);
    assert!(t.cx.debug_bounds("tab-drop-highlight").is_some());
    t.keys("escape");
    t.drop_at(right);
    assert_eq!(t.tabs(), "a T*");
    assert!(t.keyboard_is_on_the_shown_tab());
    t.cx.simulate_input("after");
    t.keys("enter");
    twice(&mut t, "after");
    assert_eq!(count(&mut t, "^["), 0);
    t.keys("escape enter");
    let sent = |cx: &mut VisualTestContext| screen(&terminal, cx).contains("^[");
    wait_for(&mut t.cx, "Esc to be sent again", sent);
}

/// A dialog opened before a new terminal's shell has started keeps the
/// keyboard, so what's typed there can't go to the shell. Closed, it gives
/// the keyboard to the new terminal.
#[gpui::test]
async fn a_new_terminal_leaves_a_dialog_the_keyboard(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    let picker_has_it = |t: &mut Opened| {
        t.workspace.update_in(&mut t.cx, |w, window, cx| {
            matches!(&w.modal, Some(Modal::GoToFile { search, .. })
                if search.read(cx).focus_handle(cx).contains_focused(window, cx))
        })
    };
    // Beside the only tab, and then as another tab.
    t.act(|w, _, window, cx| {
        w.send_tab_across(window, cx);
        w.go_to_file(window, cx);
    });
    t.terminals(2);
    assert_eq!(t.tabs(), "T! | T*");
    assert!(picker_has_it(&mut t));
    t.keys("escape");
    assert!(t.keyboard_is_on_the_shown_tab());
    t.act(|w, worktree, window, cx| {
        w.open_terminal(worktree, window, cx);
        w.go_to_file(window, cx);
    });
    t.terminals(3);
    assert!(picker_has_it(&mut t));
    t.keys("escape");
    assert_eq!(t.tabs(), "T! | T T*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// A terminal opens in the pane it was asked for in, even if the other is
/// the one used by the time its shell has started, or in the only one left.
#[gpui::test]
async fn a_new_terminal_opens_where_it_was_asked_for(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt", "b.txt"]);
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "a! | b*");
    t.act(|w, worktree, window, cx| {
        w.open_terminal(worktree, window, cx);
        w.focus_pane(Side::Left, window, cx);
    });
    t.terminals(1);
    assert_eq!(t.tabs(), "a! | b T*");
    assert!(t.keyboard_is_on_the_shown_tab());
    t.keys("CMD-alt-left");
    t.act(|w, worktree, window, cx| {
        w.open_terminal(worktree, window, cx);
        w.send_tab_across(window, cx);
    });
    t.terminals(2);
    assert_eq!(t.tabs(), "a T* b T");
}

/// However quick a drag is, the tab goes where it's let go of: with one
/// move, or with everything done before the next frame is drawn.
#[gpui::test]
async fn a_quick_drag_still_splits(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt", "b.txt", "c.txt"]);
    let none = Modifiers::none();
    let right = t.content(0.9);
    let from = t.bounds("tab-0").center();
    t.cx.simulate_mouse_down(from, MouseButton::Left, none);
    t.cx.simulate_mouse_move(right, MouseButton::Left, none);
    let half = t.bounds("tab-drop-highlight");
    assert_eq!(half.right(), t.content(1.).x, "shown from the first move");
    t.drop_at(right);
    assert_eq!(t.tabs(), "b c! | a*");
    t.keys("CMD-\\");
    assert_eq!(t.tabs(), "b c a*");

    for (moves, let_go) in [(10, false), (10, true), (1, true)] {
        let from = t.bounds("tab-2").center();
        let left = t.content(0.1);
        t.flick(from, left, moves, let_go);
        if !let_go {
            t.drop_at(left);
        }
        assert_eq!(t.tabs(), "a* | b c!", "{moves} moves, let go: {let_go}");
        assert!(t.keyboard_is_on_the_shown_tab());
        t.keys("CMD-\\");
        // Back as it was, for the next.
        t.act(|w, worktree, window, cx| {
            w.change_tabs(worktree, window, cx, |s| s.move_item(0, 2));
        });
        assert_eq!(t.tabs(), "b c a*");
    }
}

/// Nor does what's under the mouse matter: a file's header over the diff
/// and a terminal's find bar keep the mouse from what they cover.
#[gpui::test]
async fn a_quick_drop_on_what_blocks_the_mouse_still_splits(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_files(&["a.txt"]);
    t.act(|w, path, window, cx| w.open_review(path, Review::Local, None, window, cx));
    assert_eq!(t.tabs(), "a Changes*");
    let header = t.bounds("diff-header-a.txt");
    let (from, to) = (t.bounds("tab-0").center(), t.content(0.9));
    t.flick(from, point(to.x, header.center().y), 3, true);
    assert_eq!(t.tabs(), "Changes! | a*");
    assert!(t.keyboard_is_on_the_shown_tab());

    t.keys("CMD-\\");
    t.open_terminal();
    t.keys(if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-shift-f"
    });
    assert_eq!(t.tabs(), "Changes a T*");
    let (from, bar) = (t.bounds("tab-1").center(), t.bounds("terminal-find"));
    t.flick(from, bar.center(), 3, true);
    assert_eq!(t.tabs(), "Changes T! | a*");
    assert!(t.keyboard_is_on_the_shown_tab());
}

/// Saves terminals numbered from 1, each with its shell in one of `folders`
/// or in the worktree, split where `start` says.
fn save_split(
    config: &Path,
    worktree: &Path,
    folders: &[Option<PathBuf>],
    start: usize,
) -> PathBuf {
    use crate::saved_terminals as saved;
    let terminal = |(ix, cwd): (usize, &Option<PathBuf>)| saved::SavedTerminal {
        history: None,
        number: ix + 1,
        cwd: cwd.clone(),
        running: None,
        lines: format!("shell {}\r\n", ix + 1).into(),
    };
    let folder = saved::folder(config);
    let state = saved::SavedWorktree {
        version: saved::VERSION,
        path: worktree.to_path_buf(),
        project: worktree.to_path_buf(),
        saved_at: 0,
        shown: Some(start),
        split: Some(SavedSplit {
            start,
            left: 0,
            right: start,
            share: 0.4,
        }),
        terminals: folders.iter().enumerate().map(terminal).collect(),
    };
    saved::save(&folder, &state).unwrap();
    folder
}

/// The numbers of the terminals saved for a worktree, and its split.
fn on_disk(folder: &Path, worktree: &Path) -> (Vec<usize>, Option<SavedSplit>) {
    let all = crate::saved_terminals::load_all(folder);
    let state = &all[worktree];
    let numbers = state.terminals.iter().map(|t| t.number).collect();
    (numbers, state.split)
}

/// Quitting before the saved terminals are back keeps them side by side,
/// with one opened meanwhile where restoring would have put it.
#[gpui::test]
async fn quitting_while_restoring_keeps_the_split(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config = dir.path().join("config.json");
    let path = root.canonicalize().unwrap();
    let folder = save_split(&config, &path, &[None, None], 1);
    let (window, mut cx) = open(cx, config);
    let workspace = window.root(&mut cx).unwrap();
    load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(path.clone(), window, cx);
        let shell = crate::terminal::spawn(&path, None).unwrap();
        w.attach_new_terminal(&path, Place::Here, shell, window, cx);
        w.save_terminals(true, cx);
    });
    let split = SavedSplit {
        start: 1,
        left: 0,
        right: 2,
        share: 0.4,
    };
    let expected = (vec![1, 2, 3], Some(split));
    assert_eq!(on_disk(&folder, &path), expected);
    // Not quitting after all ends up the same.
    wait_for(&mut cx, "the terminals", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&path].terminals().count() == 3)
    });
    workspace.update(&mut cx, |w, cx| w.save_terminals(true, cx));
    assert_eq!(on_disk(&folder, &path), expected);
}

/// A worktree that's missing, with terminals saved in two panes. A shell
/// starts only if its own folder is there, so any of them can fail.
struct Offline {
    _dir: tempfile::TempDir,
    path: PathBuf,
    folder: PathBuf,
    shells: Vec<PathBuf>,
    workspace: Entity<Workspace>,
    cx: VisualTestContext,
}

impl Offline {
    /// `count` terminals, the first `start` on the left. Those `fails` says
    /// yes to can't start.
    fn new(
        cx: &mut TestAppContext,
        count: usize,
        start: usize,
        fails: impl Fn(usize) -> bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shells: Vec<PathBuf> = (0..count)
            .map(|ix| dir.path().join(format!("shell-{ix}")))
            .collect();
        for shell in (0..count).filter(|&ix| !fails(ix)).map(|ix| &shells[ix]) {
            fs::create_dir(shell).unwrap();
        }
        let path = dir.path().join("offline");
        let config = dir.path().join("config.json");
        let folders: Vec<_> = shells.iter().cloned().map(Some).collect();
        let folder = save_split(&config, &path, &folders, start);
        let (window, mut cx) = open(cx, config);
        let workspace = window.root(&mut cx).unwrap();
        wait_for(&mut cx, "saves loaded", |cx| {
            workspace.read_with(cx, |w, _| w.saves.is_loaded())
        });
        workspace.update_in(&mut cx, |w, window, cx| {
            w.restore_terminals(&path, window, cx)
        });
        let mut offline = Self {
            _dir: dir,
            path,
            folder,
            shells,
            workspace,
            cx,
        };
        offline.settle((0..count).filter(|&ix| fails(ix)).count());
        offline
    }

    /// Waits until all but `failed` of the saved terminals are back.
    fn settle(&mut self, failed: usize) {
        let (path, count) = (&self.path, self.shells.len());
        wait_for(&mut self.cx, "the terminals to start or fail", |cx| {
            self.workspace.read_with(cx, |w, _| {
                w.failed_restores(path) == failed
                    && w.sessions[path].terminals().count() >= count - failed
            })
        });
    }

    /// Retry, once the folder of the shell at `ix` is there.
    fn retry(&mut self, ix: usize, still_failing: usize) {
        fs::create_dir(&self.shells[ix]).unwrap();
        self.workspace.update_in(&mut self.cx, |w, window, cx| {
            w.manage_failed_restores(&self.path, window, cx)
        });
        self.cx.simulate_prompt_answer("Retry");
        // Whenever Heatblast quits meanwhile, the same is saved.
        let before = self.saved();
        while self.cx.executor().tick() {
            assert_eq!(self.saved(), before, "quit while {ix} is retried");
        }
        self.settle(still_failing);
    }

    /// The numbers of the terminals on each side, as saved now.
    fn saved(&mut self) -> (Vec<usize>, Vec<usize>) {
        self.workspace
            .update(&mut self.cx, |w, cx| w.save_terminals(true, cx));
        let (mut left, split) = on_disk(&self.folder, &self.path);
        let split = split.expect("still split on disk");
        assert_eq!(split.share, 0.4);
        let right = left.split_off(split.start);
        (left, right)
    }

    /// The same, as open now.
    fn open(&mut self) -> (Vec<usize>, Vec<usize>) {
        self.workspace.read_with(&self.cx, |w, _| {
            let session = &w.sessions[&self.path];
            assert!(session.is_sound());
            let numbers = |side| {
                let items = session.items[session.pane(side)].iter();
                items
                    .map(|item| match item {
                        Item::Terminal { number, .. } => *number,
                        _ => panic!("only terminals"),
                    })
                    .collect()
            };
            (numbers(Side::Left), numbers(Side::Right))
        })
    }
}

/// Terminals that couldn't start keep their side and their order, in what's
/// saved and when they're tried again, whichever failed and whichever is
/// back first.
#[gpui::test]
async fn terminals_that_failed_come_back_on_their_side(cx: &mut TestAppContext) {
    for (start, failing) in (1..3).flat_map(|start| (1..8usize).map(move |mask| (start, mask))) {
        let fails = |ix: usize| failing & (1 << ix) != 0;
        let both = ((1..=start).collect::<Vec<_>>(), (start + 1..=3).collect());
        let ascending: Vec<usize> = (0..3).filter(|&ix| fails(ix)).collect();
        let descending: Vec<usize> = ascending.iter().rev().copied().collect();
        let mut orders = vec![ascending, descending];
        orders.dedup();
        for order in orders {
            let case = format!("{start} on the left, back in order {order:?}");
            let mut offline = Offline::new(cx, 3, start, fails);
            assert_eq!(offline.saved(), both, "{case}, before a retry");
            // A side with none back is saved showing what it did: its first.
            let split = on_disk(&offline.folder, &offline.path).1.unwrap();
            if (0..start).all(fails) {
                assert_eq!(split.left, 0, "{case}");
            }
            if (start..3).all(fails) {
                assert_eq!(split.right, start, "{case}");
            }
            for (done, &ix) in order.iter().enumerate() {
                offline.retry(ix, order.len() - done - 1);
                assert_eq!(offline.saved(), both, "{case}, after {ix}");
            }
            assert_eq!(offline.open(), both, "{case}");
            offline.cx.update(|window, _| window.remove_window());
        }
    }
}

/// So they do beside terminals opened since, which don't push one across.
#[gpui::test]
async fn a_failed_terminal_keeps_its_side_beside_new_ones(cx: &mut TestAppContext) {
    let mut offline = Offline::new(cx, 3, 1, |ix| ix == 2);
    assert_eq!(offline.open(), (vec![1], vec![2]));
    for _ in 0..2 {
        let path = offline.path.clone();
        let shell = crate::terminal::spawn(offline._dir.path(), None).unwrap();
        offline
            .workspace
            .update_in(&mut offline.cx, |w, window, cx| {
                w.attach_new_terminal(&path, Place::In(Side::Left), shell, window, cx)
            });
    }
    assert_eq!(offline.open(), (vec![1, 4, 5], vec![2]));
    assert_eq!(offline.saved(), (vec![1, 4, 5], vec![2, 3]));
    offline.retry(2, 0);
    assert_eq!(offline.open(), (vec![1, 4, 5], vec![2, 3]));
    assert_eq!(offline.saved(), (vec![1, 4, 5], vec![2, 3]));
}

/// A file opened while a worktree's terminals are still coming back joins
/// them on the right: the split isn't lost, on screen or in what's saved.
#[gpui::test]
async fn a_file_opened_while_restoring_keeps_the_split(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    t.open_terminal();
    t.open_terminal();
    t.keys("CMD-\\ CMD-1");
    assert_eq!(t.tabs(), "T* T | T!");
    let config_path = t._dir.path().join("config.json");
    t.act(|w, _, _, cx| w.save_terminals(true, cx));
    t.cx.update(|window, _| window.remove_window());
    let Opened {
        _dir,
        root,
        workspace,
        worktree,
        cx: first,
    } = t;
    drop(workspace);
    first.run_until_parked();

    let (window, mut second) = open(cx, config_path);
    let workspace = window.root(&mut second).unwrap();
    load_project_and_saves(&workspace, &root, &mut second);
    second.simulate_resize(size(px(1280.), px(800.)));
    workspace.update_in(&mut second, |w, window, cx| {
        window.activate_window();
        w.select(worktree.clone(), window, cx);
        w.open_file(&worktree, Path::new("a.txt"), window, cx);
    });
    let mut t = Opened {
        _dir,
        root,
        workspace,
        worktree,
        cx: second,
    };
    t.terminals(3);
    assert_eq!(t.tabs(), "T! T | T a*");
    assert!(t.keyboard_is_on_the_shown_tab());
    // What restoring wrote, with no other save.
    let folder = t
        .workspace
        .read_with(&t.cx, |w, _| w.saves.folder().to_path_buf());
    wait_for(&mut t.cx, "the save", |cx| {
        t.workspace.read_with(cx, |w, _| w.saves.is_written())
    });
    let saved = crate::saved_terminals::load_all(&folder);
    let split = saved[&t.worktree].split.expect("still split on disk");
    assert_eq!((split.start, split.left, split.right), (2, 0, 2));
}

/// Two terminals side by side come back side by side, with the same ones
/// shown; a file between them doesn't confuse it.
#[gpui::test]
async fn the_split_comes_back_after_a_restart(cx: &mut TestAppContext) {
    let mut t = Opened::new(cx);
    t.open_terminal();
    t.open_files(&["a.txt"]);
    t.open_terminal();
    t.open_terminal();
    assert_eq!(t.tabs(), "T a T T*");
    t.keys("CMD-4 CMD-\\ CMD-2 CMD-\\");
    assert_eq!(t.tabs(), "T T! | T a*");
    t.keys("CMD-1");
    assert_eq!(t.tabs(), "T* T | T a!");
    let config_path = t._dir.path().join("config.json");
    let line = t.bounds("pane-divider").center();
    let none = Modifiers::none();
    let to = line - point(px(80.), px(0.));
    t.cx.simulate_mouse_down(line, MouseButton::Left, none);
    for _ in 0..3 {
        t.cx.simulate_mouse_move(to, MouseButton::Left, none);
    }
    t.cx.simulate_mouse_up(to, MouseButton::Left, none);
    t.cx.run_until_parked();
    let width = t.bounds("pane-Left").size.width;
    t.act(|w, _, _, cx| w.save_terminals(true, cx));
    t.cx.update(|window, _| window.remove_window());
    let Opened {
        _dir,
        root,
        workspace,
        worktree,
        cx: first,
    } = t;
    drop(workspace);
    first.run_until_parked();

    let (window, mut second) = open(cx, config_path);
    let workspace = window.root(&mut second).unwrap();
    load_project_and_saves(&workspace, &root, &mut second);
    second.simulate_resize(size(px(1280.), px(800.)));
    workspace.update_in(&mut second, |w, window, cx| {
        window.activate_window();
        w.select(worktree.clone(), window, cx)
    });
    let mut t = Opened {
        _dir,
        root,
        workspace,
        worktree,
        cx: second,
    };
    t.terminals(3);
    // The file isn't there; its pane shows the terminal it has.
    assert_eq!(t.tabs(), "T* T | T!");
    assert!(t.keyboard_is_on_the_shown_tab());
    assert_eq!(t.bounds("pane-Left").size.width, width);
    // Saving again changes nothing.
    let saved = |t: &mut Opened| {
        t.workspace.update(&mut t.cx, |w, cx| {
            w.terminals_to_save(&t.worktree, false, cx).unwrap().split
        })
    };
    let split = saved(&mut t).unwrap();
    assert_eq!((split.start, split.left, split.right), (2, 0, 2));
    // In one pane, or with a side that only has a file, there's none.
    t.keys("CMD-alt-right CMD-\\");
    assert_eq!(saved(&mut t), None);
    t.open_files(&["a.txt"]);
    t.keys("CMD-\\");
    assert!(t.tabs().ends_with("| a*"));
    assert_eq!(saved(&mut t), None);
}

/// One pane and then two, as PNGs. The folder has a fixed name, so pictures
/// from two builds can be compared: with one pane they should be the same.
/// `cargo test split_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn split_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, made) = repo();
    let fixed = std::env::temp_dir().join("heatblast-split-screenshots");
    let _ = fs::remove_dir_all(&fixed);
    fs::create_dir(&fixed).unwrap();
    let root = fixed.canonicalize().unwrap().join("app");
    fs::rename(&made, &root).unwrap();
    let code = "// Renews a session that is about to end.\nuse std::time::Duration;\n\n\
                pub fn refresh(id: &str) -> Option<Session> {\n    \
                let left = Duration::from_secs(30);\n    renew(id, left)\n}\n";
    fs::write(root.join("session.rs"), code).unwrap();
    fs::write(root.join("notes.md"), "# Notes\n\nSome *text* here.\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-q", "-m", "Add sessions"]);
    fs::write(
        root.join("session.rs"),
        code.replace("from_secs(30)", "from_secs(60)"),
    )
    .unwrap();

    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(1280.), px(800.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    cx.update_window(window.into(), |_, window, _| window.activate_window())
        .unwrap();
    let settle = |cx: &mut HeadlessAppContext| {
        let until = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < until {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
        };
    let shoot = |cx: &mut HeadlessAppContext, name: &str| {
        settle(cx);
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("split-{name}.png")))
            .unwrap();
    };

    update(&mut cx, &mut |w, _, cx| w.insert_project(root.clone(), cx));
    settle(&mut cx);
    let mut path = PathBuf::new();
    update(&mut cx, &mut |w, window, cx| {
        path = w.projects[0].worktrees[0].entry.path.clone();
        w.select(path.clone(), window, cx);
    });
    shoot(&mut cx, "one-empty");
    update(&mut cx, &mut |w, window, cx| {
        w.open_review(&path, Review::Local, None, window, cx);
        w.open_file(&path, Path::new("notes.md"), window, cx);
        w.open_file(&path, Path::new("session.rs"), window, cx);
    });
    shoot(&mut cx, "one-file");
    update(&mut cx, &mut |w, window, cx| {
        w.activate(&path, 0, window, cx)
    });
    shoot(&mut cx, "one-changes");
    update(&mut cx, &mut |w, _, cx| w.show_side_tabs(true, cx));
    shoot(&mut cx, "one-side-tabs");
    update(&mut cx, &mut |w, _, cx| w.show_side_tabs(false, cx));

    // An agent's terminal, with a tab being dragged beside it.
    update(&mut cx, &mut |w, window, cx| {
        w.open_terminal(&path, window, cx)
    });
    settle(&mut cx);
    let fill = "clear; printf 'I moved the renewal into refresh().\\n\\n  edited  session.rs\\n  \
                ran     12 tests, all pass\\n\\n> '; cat\r";
    let type_in = |cx: &mut HeadlessAppContext, text: &str| {
        cx.update_window(window.into(), |_, window, cx| {
            for c in text.chars() {
                let key = match c {
                    '\r' => "enter".to_string(),
                    ' ' => "space".to_string(),
                    c => c.to_string(),
                };
                let keystroke = gpui::Keystroke {
                    modifiers: Modifiers::none(),
                    key,
                    key_char: (c != '\r').then(|| c.to_string()),
                };
                window.dispatch_keystroke(keystroke, cx);
            }
        })
        .unwrap();
    };
    type_in(&mut cx, fill);
    settle(&mut cx);
    let mouse = |cx: &mut HeadlessAppContext, at: Point<Pixels>, down: Option<bool>| {
        cx.update_window(window.into(), |_, window, cx| {
            let event = match down {
                Some(true) => gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: MouseButton::Left,
                    position: at,
                    click_count: 1,
                    ..Default::default()
                }),
                Some(false) => gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: MouseButton::Left,
                    position: at,
                    click_count: 1,
                    ..Default::default()
                }),
                None => gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: at,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                }),
            };
            window.dispatch_event(event, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    // On the first tab, and then over the content's right side.
    let (tab, right) = (point(px(320.), px(86.)), point(px(930.), px(420.)));
    mouse(&mut cx, tab, None);
    mouse(&mut cx, tab, Some(true));
    mouse(&mut cx, tab + point(px(8.), px(8.)), None);
    mouse(&mut cx, right, None);
    mouse(&mut cx, right, None);
    shoot(&mut cx, "two-dragging");
    mouse(&mut cx, right, Some(false));
    update(&mut cx, &mut |w, _, _| {
        assert!(w.sessions[&path].split.is_some(), "the drop splits")
    });
    shoot(&mut cx, "two-changes");
    update(&mut cx, &mut |w, window, cx| {
        w.open_file(&path, Path::new("session.rs"), window, cx)
    });
    shoot(&mut cx, "two-file");
    update(&mut cx, &mut |w, window, cx| {
        w.focus_pane(Side::Left, window, cx)
    });
    shoot(&mut cx, "two-agent");
    update(&mut cx, &mut |w, _, cx| w.show_side_tabs(true, cx));
    shoot(&mut cx, "two-side-tabs");
    update(&mut cx, &mut |w, _, cx| w.show_side_tabs(false, cx));

    // The narrowest pane, with what needs the most room in it.
    let find = |cx: &mut HeadlessAppContext| {
        let keys = if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        };
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse(keys).unwrap(), cx)
        })
        .unwrap();
        type_in(cx, "session");
    };
    // The tab, whether it's searched, and the picture's name.
    for (tab, search, name) in [
        ("Changes", false, "diff"),
        ("Terminal", true, "terminal-find"),
        ("session.rs", true, "editor-find"),
    ] {
        update(&mut cx, &mut |w, window, cx| {
            let session = &w.sessions[&path];
            let ix = session.items.iter().position(|item| match item {
                Item::Local => tab == "Changes",
                Item::Terminal { .. } => tab == "Terminal",
                Item::Editor(editor) => editor.read(cx).name() == tab,
                Item::Since => false,
            });
            w.activate(&path, ix.unwrap(), window, cx);
            let session = w.sessions.get_mut(&path).unwrap();
            let side = session.side_of(session.active);
            session.split.as_mut().unwrap().share = match side {
                Side::Left => 0.05,
                Side::Right => 0.95,
            };
            cx.notify();
        });
        settle(&mut cx);
        if search {
            find(&mut cx);
        }
        shoot(&mut cx, &format!("two-narrow-{name}"));
        if search {
            cx.update_window(window.into(), |_, window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx)
            })
            .unwrap();
        }
    }
    fs::remove_dir_all(&fixed).unwrap();
}

/// Two terminals side by side, each redrawing its whole screen as fast as it
/// can, as an agent does while it works. A frame should take no longer than
/// with one: the window has the same number of cells either way.
/// `cargo test --profile local split_heavy_output -- --ignored --nocapture`.
#[test]
#[ignore = "measures; takes 15 s of heavy output"]
#[cfg(target_os = "macos")]
fn split_heavy_output() {
    use gpui::{AppContext as _, HeadlessAppContext};

    let (dir, root) = repo();
    let redraw = dir.path().join("redraw.py");
    fs::write(
        &redraw,
        r#"import os, sys, time
w, h = os.get_terminal_size()
n, end = 0, time.time() + 5
while time.time() < end:
    out = ["\x1b[H"]
    for r in range(h - 2):
        out.append("\x1b[%dm%s\x1b[0m\r\n" % (31 + (r + n) % 6, ("redraw %d row %d " % (n, r)).ljust(w - 1, "-")))
    sys.stdout.write("".join(out)); sys.stdout.flush(); n += 1
print("\nredraws done %d" % n)
"#,
    )
    .unwrap();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(1728.), px(1117.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    let settle = |cx: &mut HeadlessAppContext, ms: u64| {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
        };
    update(&mut cx, &mut |w, _, cx| w.insert_project(root.clone(), cx));
    settle(&mut cx, 1500);
    update(&mut cx, &mut |w, window, cx| {
        window.activate_window();
        w.config.layout.left.open = false;
        w.config.layout.right.open = false;
        let path = w.projects[0].worktrees[0].entry.path.clone();
        w.select(path.clone(), window, cx);
        w.open_terminal(&path, window, cx);
    });
    settle(&mut cx, 3000);

    let command = format!("clear; python3 '{}'\r", redraw.display());
    for count in [1, 2] {
        if count == 2 {
            update(&mut cx, &mut |w, window, cx| w.send_tab_across(window, cx));
            settle(&mut cx, 3000);
        }
        let mut terminals = Vec::new();
        update(&mut cx, &mut |w, _, _| terminals = w.shown_terminals());
        assert_eq!(terminals.len(), count);
        for terminal in &terminals {
            let grid = cx.update(|cx| {
                let terminal = terminal.read(cx);
                terminal.type_text(&command);
                terminal.grid_size()
            });
            println!("  grid {grid:?}");
        }
        let started = Instant::now();
        let mut frames = Vec::new();
        loop {
            // Drawn without the app's task queue, as `programs_heavy_output`
            // does it.
            let frame = Instant::now();
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
            frames.push(frame.elapsed());
            let done = cx.update(|cx| {
                terminals
                    .iter()
                    .all(|t| t.read(cx).screen_text().contains("redraws done"))
            });
            if done {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "never done");
            std::thread::sleep(Duration::from_millis(16));
        }
        frames.sort();
        let at = |q: f64| {
            let ix = ((frames.len() - 1) as f64 * q) as usize;
            frames[ix].as_secs_f64() * 1000.
        };
        println!(
            "{count} redrawing: {} frames, median {:.2} ms, p99 {:.2} ms, worst {:.2} ms",
            frames.len(),
            at(0.5),
            at(0.99),
            at(1.0),
        );
    }
}
