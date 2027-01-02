//! Runs real programs in a terminal drawn offscreen with GPUI's Metal
//! renderer: Claude Code, vim, top and a flood of output. Each step checks
//! the screen as text and saves a screenshot, so the result can be looked
//! at as well as asserted.
//!
//! These need the programs installed (and `claude` logged in), so they are
//! ignored by default:
//!
//! ```sh
//! cargo test programs -- --ignored --test-threads 1
//! ```
//!
//! Screenshots go to `target/screenshots/programs`, or `$HEATBLAST_SCREENSHOTS`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Entity, HeadlessAppContext, Keystroke, Pixels, Size,
    WindowHandle, div, prelude::*, px, size,
};

use super::status::Heat;
use super::{TerminalView, spawn};
use crate::theme;

/// Holds the terminal at a size the test can change, as resizing the window
/// would.
struct Frame {
    terminal: Entity<TerminalView>,
    size: Size<Pixels>,
}

impl Render for Frame {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div().size_full().bg(theme::app_bg()).child(
            div()
                .w(self.size.width)
                .h(self.size.height)
                .child(self.terminal.clone()),
        )
    }
}

pub struct Harness {
    pub cx: HeadlessAppContext,
    window: WindowHandle<Frame>,
    pub terminal: Entity<TerminalView>,
    out: PathBuf,
}

impl Harness {
    pub fn new(cwd: &Path, name: &str, frame: Size<Pixels>) -> Self {
        let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target/screenshots"))
            .join("programs")
            .join(name);
        std::fs::create_dir_all(&out).unwrap();

        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(gpui_platform_apple::AppleTextSystem::new()),
            Arc::new(crate::icons::Assets),
            gpui_platform::current_headless_renderer,
        );
        cx.allow_parking();
        cx.update(|app| app.text_system().add_fonts(theme::bundled_fonts()))
            .unwrap();
        let spawned = spawn(cwd, None).unwrap();
        let window = cx
            .open_window(frame, move |window, cx| {
                let terminal = cx.new(|cx| TerminalView::new(spawned, window, cx));
                let focus = terminal.read(cx).focus_handle.clone();
                window.focus(&focus, cx);
                cx.new(|_| Frame {
                    terminal,
                    size: frame,
                })
            })
            .unwrap();
        // In front, as a person's window would be: only then does the
        // terminal look focused.
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        let terminal = cx.update(|app| window.read(app).unwrap().terminal.clone());
        let mut harness = Self {
            cx,
            window,
            terminal,
            out,
        };
        harness.settle(50);
        harness
    }

    /// Draws a frame and runs whatever is waiting, for `ms` of real time.
    pub fn settle(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        loop {
            self.draw();
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Draws one frame and returns how long it took.
    pub fn draw(&mut self) -> Duration {
        self.cx.run_until_parked();
        let started = Instant::now();
        self.cx
            .update_window(self.window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        let took = started.elapsed();
        self.cx.run_until_parked();
        took
    }

    /// Draws one frame without running pending tasks, and returns how long
    /// it took.
    pub fn draw_only(&mut self) -> Duration {
        let started = Instant::now();
        self.cx
            .update_window(self.window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        started.elapsed()
    }

    pub fn screen(&mut self) -> String {
        self.cx.update(|app| self.terminal.read(app).screen_text())
    }

    /// Waits until `done` is true of the screen, and returns the screen.
    pub fn wait_for(&mut self, what: &str, secs: u64, done: impl Fn(&str) -> bool) -> String {
        let started = Instant::now();
        loop {
            self.settle(30);
            let screen = self.screen();
            if done(&screen) {
                return screen;
            }
            if started.elapsed() > Duration::from_secs(secs) {
                self.shoot(&format!("timeout-{}", what.replace(' ', "-")));
                panic!("timed out waiting for {what}. The screen:\n{screen}");
            }
        }
    }

    /// Sends bytes to the program as if typed, bypassing key handling.
    pub fn type_raw(&mut self, text: &str) {
        self.cx
            .update(|app| self.terminal.read(app).type_text(text));
    }

    /// Presses keys through the window, as a person would: key bindings,
    /// then the terminal's key handler, then the input handler for text.
    pub fn press(&mut self, keystrokes: &'static str) {
        for keystroke in keystrokes.split(' ') {
            let keystroke = Keystroke::parse(keystroke).unwrap();
            self.cx
                .update_window(self.window.into(), |_, window, cx| {
                    window.dispatch_keystroke(keystroke, cx);
                })
                .unwrap();
            self.settle(15);
        }
    }

    /// Clicks the middle of a cell, as a person would.
    pub fn click_cell(&mut self, col: usize, row: usize) {
        let layout = self.cx.update(|app| self.terminal.read(app).layout.get());
        let position = gpui::point(
            layout.origin.x + layout.cell_width * (col as f32 + 0.5),
            layout.origin.y + layout.line_height * (row as f32 + 0.5),
        );
        let events = [
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers: Default::default(),
                click_count: 1,
            }),
        ];
        for event in events {
            self.cx
                .update_window(self.window.into(), |_, window, cx| {
                    window.dispatch_event(event, cx);
                })
                .unwrap();
            self.settle(15);
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.cx
            .update(|app| app.write_to_clipboard(ClipboardItem::new_string(text.into())));
        self.press("cmd-v");
    }

    pub fn resize(&mut self, frame: Size<Pixels>) {
        self.cx.update(|app| {
            self.window
                .update(app, |f, _, cx| {
                    f.size = frame;
                    cx.notify();
                })
                .unwrap()
        });
        self.settle(50);
    }

    pub fn grid_size(&mut self) -> (usize, usize) {
        self.cx.update(|app| {
            let layout = self.terminal.read(app).layout.get();
            (layout.cols, layout.rows)
        })
    }

    pub fn shoot(&mut self, name: &str) {
        self.settle(30);
        let image = self.cx.capture_screenshot(self.window.into()).unwrap();
        let path = self.out.join(format!("{name}.png"));
        image.save(&path).unwrap();
        println!("saved {}", path.display());
    }
}

fn repo_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The row of the screen holding `text`.
fn row_of(screen: &str, text: &str) -> Option<usize> {
    screen.lines().position(|line| line.contains(text))
}

/// Starts a shell and waits for its prompt, with a marker on screen.
fn shell(name: &str, cwd: &Path, frame: Size<Pixels>) -> Harness {
    let mut h = Harness::new(cwd, name, frame);
    h.type_raw("clear; echo shell-ready\r");
    h.wait_for("the shell", 20, |s| s.lines().any(|l| l == "shell-ready"));
    h
}

/// Waits for the shell to take commands again after a program exits,
/// typing a marker until it is echoed back.
fn back_in_shell(h: &mut Harness) {
    let started = Instant::now();
    loop {
        h.type_raw("echo back-in-shell\r");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            h.settle(50);
            if h.screen().lines().any(|l| l == "back-in-shell") {
                return;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the shell never came back:\n{}",
            h.screen()
        );
    }
}

/// The size the PTY reports to programs, from `stty size`.
fn pty_size(h: &mut Harness) -> (usize, usize) {
    h.type_raw("clear; echo \"size:$(stty size)\"\r");
    let screen = h.wait_for("stty size", 10, |s| {
        s.lines().any(|l| l.starts_with("size:"))
    });
    let line = screen.lines().find(|l| l.starts_with("size:")).unwrap();
    let mut parts = line["size:".len()..].split_whitespace();
    let rows = parts.next().unwrap().parse().unwrap();
    let cols = parts.next().unwrap().parse().unwrap();
    (cols, rows)
}

/// Each agent's flame follows it from start to exit. Every one is asked
/// something small, so this uses a little of each account.
#[test]
#[ignore = "runs claude, codex and opencode, and asks each something"]
fn programs_agents_flames() {
    let wait_for = |h: &mut Harness, expected: Option<Heat>, who: &str| {
        let started = Instant::now();
        loop {
            h.settle(30);
            let flame = h.cx.update(|app| {
                h.terminal.update(app, |view, cx| {
                    view.poll_foreground(cx);
                    view.flame().cloned()
                })
            });
            if flame.as_ref().map(|flame| flame.heat) == expected {
                assert!(flame.is_none_or(|flame| flame.who == who));
                return;
            }
            if started.elapsed() > Duration::from_secs(90) {
                h.shoot(&format!("timeout-{who}"));
                panic!("{who}: {flame:?}, not {expected:?}:\n{}", h.screen());
            }
        }
    };
    let ask = |h: &mut Harness, text: &str| {
        h.type_raw(text);
        h.settle(500);
        h.press("enter");
    };
    for (command, who) in [
        ("claude --model haiku --permission-mode default", "Claude"),
        ("codex", "Codex"),
        ("opencode", "OpenCode"),
    ] {
        let mut h = shell("agents", &repo_dir(), size(px(1000.), px(640.)));
        wait_for(&mut h, None, who);
        h.type_raw(&format!("clear; {command}\r"));
        wait_for(&mut h, Some(Heat::Quiet), who);
        h.settle(4000);
        ask(&mut h, "Reply with just the word kettle.");
        wait_for(&mut h, Some(Heat::Working), who);
        wait_for(&mut h, Some(Heat::Done), who);
        h.terminal.clone().update(&mut h.cx, |view, _| view.look());
        wait_for(&mut h, Some(Heat::Quiet), who);
        if who == "Claude" {
            h.settle(1000);
            ask(&mut h, "Run exactly this: touch target/flame-test");
            wait_for(&mut h, Some(Heat::Working), who);
            wait_for(&mut h, Some(Heat::NeedsYou), who);
            h.settle(1000);
            h.press("escape");
            wait_for(&mut h, Some(Heat::Quiet), who);
        }
        h.settle(1000);
        ask(&mut h, "/exit");
        wait_for(&mut h, None, who);
        println!("{who}'s flame followed it");
    }
}

#[test]
#[ignore = "runs claude; writes screenshots"]
fn programs_claude_code() {
    let mut h = shell("claude", &repo_dir(), size(px(1000.), px(640.)));
    // Started from inside a Claude Code session, as these tests usually
    // are, the shell must not have inherited that session's variables.
    h.type_raw("clear; env | grep -c -E '^(CLAUDECODE|CLAUDE_CODE_SESSION_ID|CLAUDE_CODE_CHILD_SESSION|TERMINFO|ALACRITTY_WINDOW_ID)=' ; echo \"term:$TERM:$TERM_PROGRAM\"\r");
    let screen = h.wait_for("the environment check", 10, |s| s.contains("term:"));
    assert!(
        screen.lines().any(|l| l == "0"),
        "inherited variables leaked:\n{screen}"
    );
    assert!(screen.contains("term:xterm-256color:Heatblast"), "{screen}");

    h.type_raw("clear; claude\r");
    h.wait_for("Claude Code to start", 40, |s| {
        s.contains("Claude Code") && s.contains('❯')
    });
    h.settle(1500);
    h.shoot("1-start");

    // Typed through the real key path: printable keys reach the program
    // through the input handler, Shift+Enter as ESC CR, a new line.
    h.press("h e l l o space w o r l d");
    h.press("shift-enter");
    h.press("s e c o n d space l i n e");
    let screen = h.wait_for("the typed prompt", 10, |s| s.contains("second line"));
    let first = row_of(&screen, "hello world").expect("first line typed");
    assert_eq!(row_of(&screen, "second line"), Some(first + 1), "{screen}");
    h.shoot("2-typed");

    // Esc reaches Claude Code: it offers to clear the input.
    let before = h.screen();
    h.press("escape");
    h.settle(400);
    assert_ne!(h.screen(), before, "Esc did nothing");
    h.shoot("3-escape");

    // Ctrl-C clears the input.
    h.press("ctrl-c");
    h.wait_for("Ctrl-C to clear the input", 10, |s| {
        !s.contains("hello world")
    });
    h.shoot("4-ctrl-c");

    // Arrow keys move through the slash-command menu.
    h.press("/");
    let screen = h.wait_for("the command menu", 10, |s| {
        s.lines()
            .filter(|l| l.trim_start().starts_with('/') || l.contains("❯ /"))
            .count()
            >= 3
    });
    let selected = |s: &str| {
        s.lines()
            .position(|l| l.trim_start().starts_with("❯ /") && !l.starts_with("❯ /"))
    };
    let at_first = selected(&screen).expect("a highlighted command");
    h.shoot("5-slash");
    h.press("down down");
    let screen = h.wait_for("the selection to move", 10, |s| {
        selected(s) == Some(at_first + 2)
    });
    let _ = screen;
    h.shoot("6-slash-down");
    h.press("escape");
    h.press("ctrl-c");
    h.settle(300);

    // Pasted text arrives whole, as a bracketed paste, not as Enter presses.
    h.paste("first pasted line\nsecond pasted line\nthird pasted line");
    let screen = h.wait_for("the paste", 10, |s| s.contains("third pasted line"));
    assert!(screen.contains("first pasted line") && screen.contains("second pasted line"));
    h.shoot("7-paste");

    // Resizing reflows: Claude Code redraws its rules at the new width.
    h.resize(size(px(620.), px(500.)));
    let (cols, _) = h.grid_size();
    let screen = h.wait_for("Claude Code to redraw at the new width", 10, |s| {
        let widest = s
            .lines()
            .map(|l| l.chars().filter(|&c| c == '─').count())
            .max()
            .unwrap_or(0);
        widest > 0 && widest <= cols
    });
    let _ = screen;
    h.shoot("8-resized");

    // Leave, and check the PTY was told the new size.
    h.press("ctrl-c");
    h.settle(200);
    h.press("ctrl-c");
    h.settle(200);
    back_in_shell(&mut h);
    assert_eq!(pty_size(&mut h), h.grid_size());
}

#[test]
#[ignore = "writes screenshots"]
fn programs_box_drawing() {
    let mut h = shell("box-drawing", &repo_dir(), size(px(760.), px(420.)));
    let pattern = [
        "╭───────┬───────╮  ┏━━━━━━━┳━━━━━━━┓  ╔═══════╗",
        "│ light │ round │  ┃ heavy ┃ lines ┃  ║ double║",
        "├───────┼───────┤  ┣━━━━━━━╋━━━━━━━┫  ╚═══════╝",
        "│ ┌─┐ ┍━┑ ┎─┒ │  ┃ ┄┄┄ ┅┅┅ ┈┈┈ ┃  ░░▒▒▓▓██",
        "│ └─┘ ┕━┙ ┖─┚ │  ┃ ┆ ┇ ┊ ┋ ╎ ╏ ┃  ▀▄▌▐▖▗▘▝▙▚▛▜▞▟",
        "╰───────┴───────╯  ┗━━━━━━━┻━━━━━━━┛  ▁▂▃▄▅▆▇█▉▊▋▌▍▎▏",
        " ▐▛███▜▌   ╷╶┼╴╵  ╸╺╋╹╻  ╼╽╾╿",
        "▝▜█████▛▘",
        "  ▘▘ ▝▝",
        // Letters beyond ASCII share runs; the bars must still line up.
        "|café|naïve|Ωμέγα|Жизнь|→←|",
        "|abcd|abcde|abcde|abcde|ab|",
    ];
    let mut script = String::from("clear; printf '");
    for line in pattern {
        script.push_str(line);
        script.push_str("\\n");
    }
    // A coloured background behind blocks, as Claude Code's logo has.
    script.push_str(
        "\\033[38;5;209;40m ▐▛███▜▌ \\033[0m\\n\\033[38;5;209;40m▝▜█████▛▘\\033[0m\\n'\r",
    );
    h.type_raw(&script);
    h.wait_for("the pattern", 10, |s| s.contains("▁▂▃"));
    h.shoot("pattern");

    // Text an input method is composing sits at the cursor, underlined.
    h.type_raw("echo ");
    h.settle(200);
    h.cx.update(|app| {
        h.window
            .update(app, |frame, window, cx| {
                frame.terminal.update(cx, |terminal, cx| {
                    gpui::EntityInputHandler::replace_and_mark_text_in_range(
                        terminal,
                        None,
                        "にほんご",
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
    });
    h.shoot("composing");
}

/// Links under the mouse with Cmd held: a wrapped address, one whose text
/// hides where it leads, on the last row too, and one too long to show.
#[test]
#[ignore = "writes screenshots"]
fn programs_links() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = shell("links", dir.path(), size(px(420.), px(230.)));
    h.type_raw(concat!(
        "clear; printf 'Local: http://localhost:3000/a/path/that/is/long/enough/to/wrap (ready)\\n",
        "\\e]8;;https://github.com/biraj21/heatblast/pull/7\\e\\\\PR 7\\e]8;;\\e\\\\ is open\\n",
        "some output under it",
        // Past the end, so on the last row, however many fit.
        "\\e[99;8H\\e]8;;https://github.com.login.accounts.and.more.of.the.same.evil.example/a\\e\\\\github.com\\e]8;;\\e\\\\ x'; sleep 60\r",
    ));
    h.wait_for("the links", 10, |s| s.contains("github.com x"));
    for (text, name) in [
        ("localhost", "wrapped"),
        ("PR 7", "marked"),
        ("github.com x", "last-row"),
    ] {
        let position = h.cx.update(|app| h.terminal.read(app).place_of(text));
        let event = gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers: gpui::Modifiers::command(),
        });
        h.cx.update_window(h.window.into(), |_, window, cx| {
            window.dispatch_event(event, cx);
        })
        .unwrap();
        h.settle(30);
        let link = h.cx.update(|app| h.terminal.read(app).shown_link());
        assert!(link.is_some(), "{name}");
        h.shoot(name);
    }
    h.press("ctrl-c");
}

#[test]
#[ignore = "runs vim; writes screenshots"]
fn programs_vim() {
    let mut h = shell("vim", &repo_dir(), size(px(900.), px(520.)));
    h.type_raw("clear; echo before-vim\r");
    h.wait_for("the marker", 10, |s| s.lines().any(|l| l == "before-vim"));
    h.type_raw("vim -u NONE -N -c 'syntax on' -c 'set mouse=a' src/terminal/keys.rs\r");
    h.wait_for("vim to open the file", 15, |s| {
        s.contains("Turns a key press") && !s.contains("before-vim")
    });
    h.shoot("1-open");

    // Arrow keys in application-cursor mode, then typed text.
    h.press("down down down");
    h.press("i");
    h.press("X Y Z escape");
    let screen = h.wait_for("the edit", 10, |s| s.contains("XYZ"));
    let line = screen.lines().find(|l| l.contains("XYZ")).unwrap();
    assert!(line.starts_with("XYZ"), "typed at the wrong place: {line}");
    h.shoot("2-edited");

    // Find in a program that has the whole screen says only the screen is
    // searched.
    h.press("cmd-f");
    let note = h.cx.update(|app| h.terminal.read(app).screen_only_note());
    assert_eq!(note, Some(super::find::screen_only_note(None)));
    h.shoot("3-find-screen-only");
    h.press("escape");

    // With `mouse=a`, a click moves vim's cursor there.
    h.click_cell(4, 8);
    h.press("i");
    h.press("Q Q escape");
    let screen = h.wait_for("the click", 10, |s| s.contains("QQ"));
    let line = screen.lines().nth(8).unwrap_or_default();
    assert_eq!(
        line.find("QQ"),
        Some(4),
        "clicked at the wrong place:\n{screen}"
    );

    // Leaving the alternate screen brings the shell's screen back.
    h.press("escape");
    h.type_raw(":q!\r");
    h.wait_for("the shell's screen to come back", 10, |s| {
        s.lines().any(|l| l == "before-vim") && !s.contains("XYZ") && !s.contains("QQ")
    });
}

#[test]
#[ignore = "runs htop or top; writes screenshots"]
fn programs_htop() {
    let mut h = shell("htop", &repo_dir(), size(px(1000.), px(560.)));
    let htop = std::path::Path::new("/opt/homebrew/bin/htop").exists()
        || std::process::Command::new("sh")
            .args(["-c", "command -v htop"])
            .output()
            .is_ok_and(|o| o.status.success());
    h.type_raw("clear; echo before-top\r");
    h.wait_for("the marker", 10, |s| s.lines().any(|l| l == "before-top"));
    h.type_raw(if htop { "htop\r" } else { "top\r" });
    h.wait_for("the process list", 20, |s| {
        (s.contains("PID") || s.contains("Tasks")) && !s.contains("before-top")
    });
    h.settle(2500);
    h.shoot("running");
    h.press("q");
    h.wait_for("the shell's screen to come back", 10, |s| {
        s.lines().any(|l| l == "before-top")
    });
}

/// Repaint the same grids with warm GPUI text caches. Feed the parser
/// directly so the shell and the speed of the PTY don't affect the timings.
#[test]
#[ignore = "measures; run with --profile local"]
fn bench_terminal_frames() {
    let mut cx = HeadlessAppContext::new(Arc::new(gpui_platform_apple::AppleTextSystem::new()));
    cx.allow_parking();
    cx.update(|app| app.text_system().add_fonts(theme::bundled_fonts()))
        .unwrap();
    let spawned = super::spawn_shell(&repo_dir(), "/bin/cat", &[]).unwrap();
    let term = spawned.term.clone();
    let window = cx
        .open_window(size(px(1600.), px(1100.)), move |window, cx| {
            cx.new(|cx| TerminalView::new(spawned, window, cx))
        })
        .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        let mut draw = || {
            window.refresh();
            window.draw(cx).clear(cx);
        };
        draw();
        let (cols, rows) = {
            use alacritty_terminal::grid::Dimensions;
            let term = term.lock();
            (term.columns(), term.screen_lines())
        };
        println!("grid {cols}x{rows}");
        let dense = "x".repeat(cols);
        for (name, line, count) in [
            ("prompt", "$ ", 1),
            (
                "logs",
                "running test: terminal::tests::example ... ok",
                rows,
            ),
            ("dense", dense.as_str(), rows),
            (
                "links",
                "\x1b]8;;https://example.com/src/main.rs\x1b\\src/main.rs:123:45\x1b]8;;\x1b\\",
                rows,
            ),
            (
                "styled",
                "\x1b[32m✓\x1b[0m building \x1b[1;34mheatblast\x1b[0m │ 日本語",
                rows,
            ),
        ] {
            let screen = std::iter::repeat_n(line, count)
                .collect::<Vec<_>>()
                .join("\r\n");
            let mut parser: super::Processor = super::Processor::new();
            parser.advance(
                &mut *term.lock(),
                format!("\x1b[2J\x1b[H{screen}").as_bytes(),
            );
            for _ in 0..10 {
                draw();
            }
            let mut frames = [Duration::ZERO; 300];
            for frame in &mut frames {
                let started = Instant::now();
                draw();
                *frame = started.elapsed();
            }
            frames.sort_unstable();
            let percentile = |p: usize| frames[frames.len() * p / 100];
            println!(
                "{name}: median {:?}, p95 {:?}",
                percentile(50),
                percentile(95)
            );
        }
    })
    .unwrap();
}

/// How the terminal copes with a flood of output: how long it takes, how
/// long frames take meanwhile, and how quickly Ctrl-C gets through.
#[test]
#[ignore = "measures; run with --release"]
fn programs_heavy_output() {
    // 200×60 cells, the size the budget is set for.
    let mut h = shell("heavy-output", &repo_dir(), size(px(1600.), px(1100.)));
    let (cols, rows) = h.grid_size();
    println!("grid {cols}x{rows}");
    assert!(cols >= 200 && rows >= 60, "grid too small: {cols}x{rows}");

    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("50mb.txt");
    {
        use std::io::Write;
        let mut file = std::io::BufWriter::new(std::fs::File::create(&big).unwrap());
        let mut n = 0u64;
        while file.get_ref().metadata().unwrap().len() < 50 << 20 {
            for _ in 0..10_000 {
                writeln!(
                    file,
                    "{n:>9} the quick brown fox jumps over the lazy dog, again"
                )
                .unwrap();
                n += 1;
            }
            file.flush().unwrap();
        }
    }
    // A full-screen program redrawing as fast as it can for 5 seconds, the
    // way Claude Code's interface redraws while it works, then reporting how
    // many screens it got out.
    let redraw = dir.path().join("redraw.py");
    std::fs::write(
        &redraw,
        r#"import sys, time
w, h, n, end = 200, 58, 0, time.time() + 5
while time.time() < end:
    out = ["\x1b[H"]
    for r in range(h):
        out.append("\x1b[%dm%s\x1b[0m\r\n" % (31 + (r + n) % 6, ("redraw %d row %d " % (n, r)).ljust(w - 1, "-")))
    sys.stdout.write("".join(out)); sys.stdout.flush(); n += 1
print("\nredraws %d" % n)
"#,
    )
    .unwrap();

    // The same work in a terminal nobody draws, for comparison.
    let bare = |command: &str| {
        let started = Instant::now();
        let output = std::process::Command::new("script")
            .args(["-q", "/dev/null", "sh", "-c", command])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        (
            started.elapsed(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    };

    let flood = |h: &mut Harness, name: &str, command: &str, done: &str| {
        h.type_raw(&format!("clear; {command}; echo {done}\r"));
        let started = Instant::now();
        // Frames are drawn without running the app's task queue, which stays
        // busy for as long as output keeps arriving. Drawing takes the
        // terminal lock, so a frame's time includes any wait for the PTY
        // thread.
        let mut frames = Vec::new();
        let screen = loop {
            frames.push(h.draw_only());
            let screen = h.screen();
            if screen.lines().any(|l| l == done) {
                break screen;
            }
            assert!(
                started.elapsed() < Duration::from_secs(180),
                "{name} never finished"
            );
            std::thread::sleep(Duration::from_millis(16));
        };
        let total = started.elapsed();
        frames.sort();
        let at = |q: f64| frames[((frames.len() - 1) as f64 * q) as usize].as_secs_f64() * 1000.;
        println!(
            "{name}: {:.2} s, {} frames, frame median {:.2} ms, p99 {:.2} ms, worst {:.2} ms",
            total.as_secs_f64(),
            frames.len(),
            at(0.5),
            at(0.99),
            at(1.0),
        );
        (total, screen)
    };

    let cat = format!("cat '{}'", big.display());
    for (name, command) in [
        ("seq 1 10000000", "seq 1 10000000"),
        ("cat of 50 MB", cat.as_str()),
    ] {
        let done = format!("done-{}", name.len());
        let (in_terminal, _) = flood(&mut h, name, command, &done);
        let (alone, _) = bare(&format!("{command} > /dev/tty"));
        println!(
            "  in a bare PTY: {:.2} s ({:.0}% of Heatblast's time)",
            alone.as_secs_f64(),
            alone.as_secs_f64() / in_terminal.as_secs_f64() * 100.
        );
    }
    let python = format!("python3 '{}'", redraw.display());
    let (_, screen) = flood(
        &mut h,
        "full-screen redraws for 5 s",
        &python,
        "redraw-done",
    );
    let count = |text: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix("redraws "))
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or(0)
    };
    let (_, alone) = bare(&python);
    println!(
        "  {} screens drawn by the program in Heatblast, {} in a bare PTY",
        count(&screen),
        count(&alone)
    );

    // `yes` for five seconds, then Ctrl-C: how long until the prompt is back.
    h.type_raw("clear; yes heatblast-flood\r");
    h.wait_for("yes to start", 10, |s| s.contains("heatblast-flood"));
    let mut frames = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        frames.push(h.draw_only());
        std::thread::sleep(Duration::from_millis(16));
    }
    frames.sort();
    println!(
        "yes for 5 s: {} frames, frame median {:.2} ms, worst {:.2} ms",
        frames.len(),
        frames[frames.len() / 2].as_secs_f64() * 1000.,
        frames[frames.len() - 1].as_secs_f64() * 1000.
    );
    let pressed = Instant::now();
    h.press("ctrl-c");
    h.type_raw("echo stopped-yes\r");
    h.wait_for("yes to stop", 20, |s| s.lines().any(|l| l == "stopped-yes"));
    println!(
        "  ctrl-c to prompt: {:.0} ms",
        pressed.elapsed().as_secs_f64() * 1000.
    );
}

/// Measure the parent process only, with real PTYs and deterministic output.
#[test]
#[ignore = "measures heap usage; run alone"]
fn bench_terminal_memory() {
    use super::{GridSize, Processor, find, wait_until_gone};
    use crate::heap_mib;
    let mut cx = HeadlessAppContext::new(Arc::new(gpui_platform_apple::AppleTextSystem::new()));
    cx.allow_parking();
    let window = cx
        .open_window(size(px(1600.), px(1100.)), |_, cx| cx.new(|_| gpui::Empty))
        .unwrap();
    cx.run_until_parked();
    let before = heap_mib();
    let report = |stage: &str| println!("{stage}: {:.2} MiB", heap_mib() - before);
    let mut views = Vec::new();
    for _ in 0..4 {
        let spawned = super::spawn_shell(&repo_dir(), "/bin/cat", &[]).unwrap();
        let view = cx
            .update_window(window.into(), |_, window, cx| {
                cx.new(|cx| TerminalView::new(spawned, window, cx))
            })
            .unwrap();
        view.update(&mut cx, |v, _| {
            v.term.lock().resize(GridSize {
                cols: 203,
                rows: 60,
            })
        });
        views.push(view);
    }
    report("four empty terminals");
    let feed = |cx: &mut HeadlessAppContext, count| {
        let data = "build: compiling dependencies...\r\n".repeat(count);
        for view in &views {
            view.update(cx, |v, _| {
                let mut parser: Processor = Processor::new();
                parser.advance(&mut *v.term.lock(), data.as_bytes());
            });
        }
    };
    feed(&mut cx, 100);
    report("100 lines each");
    for view in &views {
        view.update(&mut cx, |v, _| v.set_on_screen(false));
    }
    cx.run_until_parked();
    report("hidden");
    feed(&mut cx, 10_000);
    report("10,000 rows of scrollback each");
    for view in &views {
        view.update(&mut cx, |v, _| {
            v.saved_lines(true);
        });
    }
    report("with saved snapshots");
    let copy = views[0].update(&mut cx, |v, _| find::copy(&v.term.lock()));
    report("with one background find copy");
    drop(copy);
    let gone = views
        .iter()
        .filter_map(|v| v.update(&mut cx, |v, _| v.watch_shell()))
        .collect();
    let grids: Vec<_> = views
        .iter()
        .map(|v| v.read_with(&cx, |v, _| Arc::downgrade(&v.term)))
        .collect();
    cx.update_window(window.into(), |_, _, _| drop(views))
        .unwrap();
    cx.run_until_parked();
    wait_until_gone(gone);
    cx.run_until_parked();
    report("all closed");
    assert!(grids.iter().all(|grid| grid.upgrade().is_none()));
}
