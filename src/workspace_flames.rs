//! The flames: what the agents in each worktree are doing. One burns for as
//! long as an agent is open, and only its heat changes, by what the agent
//! itself reports (see [`crate::terminal::status`]). Printing something, or
//! falling silent, lights and puts out nothing.

use std::path::Path;
use std::time::Duration;

use gpui::{App, Context, ElementId, FontWeight, Hsla, Task, div, prelude::*, px};

use super::{Project, Workspace, plural};
use crate::icons;
use crate::terminal::{Flame, status::Heat};
use crate::theme;

/// A working flame brightens and dims in steps this far apart, slow enough
/// that drawing them costs next to nothing.
const GLOW_EVERY: Duration = Duration::from_millis(250);
/// The steps from dimmest to brightest.
const GLOW_STEPS: u32 = 7;

#[derive(Default)]
pub(super) struct Glow {
    step: u32,
    /// Runs only while a working flame is on screen.
    task: Option<Task<()>>,
}

impl Glow {
    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        self.task.is_some()
    }

    fn opacity(&self) -> f32 {
        if self.task.is_none() {
            return 1.;
        }
        let step = self.step % (2 * GLOW_STEPS);
        let up = step.min(2 * GLOW_STEPS - step);
        0.55 + 0.45 * up as f32 / GLOW_STEPS as f32
    }
}

/// What one or more agents in the same state are doing.
pub(super) fn sentence(heat: Heat, who: &str, agents: usize) -> String {
    let many = agents > 1;
    let who = if many {
        format!("{agents} agents")
    } else {
        who.to_string()
    };
    let does = match heat {
        Heat::Quiet => return who,
        Heat::Working if many => "are working",
        Heat::Working => "is working",
        Heat::Done if many => "are done",
        Heat::Done => "is done",
        Heat::Failed => "hit an error",
        Heat::NeedsYou if many => "need you",
        Heat::NeedsYou => "needs you",
    };
    format!("{who} {does}")
}

/// The hottest of `flames`, and what those as hot are doing.
fn hottest(flames: &[&Flame]) -> Option<(Heat, String)> {
    let hot = flames.iter().max_by_key(|flame| flame.heat)?;
    let as_hot = flames.iter().filter(|flame| flame.heat == hot.heat);
    Some((hot.heat, sentence(hot.heat, &hot.who, as_hot.count())))
}

/// The two parts of the line under a name: "Claude is working" and
/// " · 5 changes", leaving out what there's none of.
fn under_name(doing: Option<String>, changes: Option<usize>) -> Option<(String, String)> {
    let changes = changes.filter(|&n| n > 0).map(|n| plural(n, "change"));
    Some(match (doing, changes) {
        (Some(doing), Some(changes)) => (doing, format!(" · {changes}")),
        (None, None) => return None,
        (doing, changes) => (doing.unwrap_or_default(), changes.unwrap_or_default()),
    })
}

impl Workspace {
    /// The hottest flame in a worktree or folder, and what it means. `None`
    /// with no agent open there.
    pub(super) fn flame_in(&self, path: &Path, cx: &App) -> Option<(Heat, String)> {
        let session = self.sessions.get(path)?;
        let flames: Vec<&Flame> = session
            .terminals()
            .filter_map(|t| t.read(cx).flame())
            .collect();
        hottest(&flames)
    }

    /// The hottest flame among a project's listed worktrees, for its heading
    /// while they're folded away.
    pub(super) fn flame_in_project(&self, project: &Project, cx: &App) -> Option<(Heat, String)> {
        let flames: Vec<&Flame> = self
            .listed_worktrees(project)
            .filter_map(|(_, worktree)| self.sessions.get(&worktree.entry.path))
            .flat_map(|session| session.terminals())
            .filter_map(|t| t.read(cx).flame())
            .collect();
        hottest(&flames)
    }

    /// The line under a worktree's or folder's name: what its agents are
    /// doing, or else what runs there, and how many files changed. `None`
    /// when there's nothing to say.
    pub(super) fn render_under_name(
        &self,
        id: impl Into<ElementId>,
        path: &Path,
        changes: Option<usize>,
        cx: &App,
    ) -> Option<gpui::Div> {
        let flame = self.flame_in(path, cx);
        let heat = flame.as_ref().map(|(heat, _)| *heat);
        let doing = match &flame {
            Some((_, doing)) => Some(doing.clone()),
            None => self.programs_in(path, cx),
        };
        let (doing, changes) = under_name(doing, changes)?;
        Some(
            div()
                .flex()
                .items_center()
                .text_xs()
                .text_color(match heat {
                    Some(Heat::NeedsYou) => theme::yellow(),
                    _ => theme::muted(),
                })
                .children(flame.map(|(heat, doing)| self.render_flame(id, heat, doing).mr(px(5.))))
                // Short of room, what runs is cut, not how many changed.
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .when(heat == Some(Heat::NeedsYou), |el| {
                            el.font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(matches!(heat, Some(Heat::Done | Heat::Failed)), |el| {
                            el.text_color(theme::text())
                        })
                        .child(doing),
                )
                .child(div().flex_none().child(changes)),
        )
    }

    /// What runs in a worktree's terminals, without an agent: the program,
    /// if it's only one, or how many terminals there are.
    fn programs_in(&self, path: &Path, cx: &App) -> Option<String> {
        let session = self.sessions.get(path)?;
        let terminals = session.terminals().count();
        let mut programs = session
            .terminals()
            .filter_map(|t| t.read(cx).foreground()?.running.as_ref());
        match (programs.next(), programs.next()) {
            (Some(program), None) => Some(program.label()),
            _ => (terminals > 0).then(|| plural(terminals, "terminal")),
        }
    }

    /// A flame, with what it means on hover.
    pub(super) fn render_flame(
        &self,
        id: impl Into<ElementId>,
        heat: Heat,
        meaning: String,
    ) -> gpui::Stateful<gpui::Div> {
        let color = match heat {
            Heat::Working => theme::flame().opacity(self.glow.opacity()),
            heat => flame_color(heat),
        };
        div()
            .id(id)
            .debug_selector(|| format!("flame-{heat:?}"))
            .flex_none()
            .child(icons::flame(heat != Heat::Quiet, px(13.), color))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(meaning.clone()).build(window, cx)
            })
    }

    /// Keeps the glow going while a working flame can be seen, and stops it
    /// once none can.
    pub(super) fn keep_glowing(&mut self, cx: &mut Context<Self>) {
        let is_working = |path: &Path| {
            self.sessions.get(path).is_some_and(|session| {
                session.terminals().any(|t| {
                    let flame = t.read(cx).flame();
                    flame.is_some_and(|flame| flame.heat == Heat::Working)
                })
            })
        };
        let seen = if self.config.layout.left.open {
            self.sessions.keys().any(|path| is_working(path))
        } else {
            // Only the tabs across the top.
            self.selected.as_deref().is_some_and(is_working)
        };
        if !seen || reduce_motion() {
            self.glow.task = None;
        } else if self.glow.task.is_none() {
            self.glow.task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(GLOW_EVERY).await;
                    let alive = this.update(cx, |this, cx| {
                        this.glow.step = this.glow.step.wrapping_add(1);
                        cx.notify();
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            }));
        }
    }
}

pub(super) fn flame_color(heat: Heat) -> Hsla {
    match heat {
        Heat::Quiet => theme::muted(),
        Heat::Working | Heat::Done | Heat::Failed => theme::flame(),
        Heat::NeedsYou => theme::yellow(),
    }
}

/// Whether the system is set to reduce motion.
fn reduce_motion() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};

        // SAFETY: `sharedWorkspace` returns an object that lives as long as
        // the process, and the setting is a BOOL.
        let reduce: Bool = unsafe {
            let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
            msg_send![workspace, accessibilityDisplayShouldReduceMotion]
        };
        reduce.as_bool()
    }
    #[cfg(not(target_os = "macos"))]
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_the_hottest_are_doing() {
        let flame = |heat, who: &str| Flame {
            heat,
            who: who.to_string().into(),
        };
        let says = |flames: &[Flame]| {
            let flames: Vec<&Flame> = flames.iter().collect();
            hottest(&flames).map(|(_, doing)| doing)
        };
        use Heat::*;
        assert_eq!(says(&[]), None);
        for (heat, one, two) in [
            (Quiet, "Claude", "2 agents"),
            (Working, "Claude is working", "2 agents are working"),
            (Done, "Claude is done", "2 agents are done"),
            (Failed, "Claude hit an error", "2 agents hit an error"),
            (NeedsYou, "Claude needs you", "2 agents need you"),
        ] {
            let claude = flame(heat, "Claude");
            assert_eq!(says(std::slice::from_ref(&claude)).as_deref(), Some(one));
            assert_eq!(says(&[claude, flame(heat, "Codex")]).as_deref(), Some(two));
        }
        // One that wants you goes before one that doesn't yet.
        let mixed = [
            flame(Working, "Claude"),
            flame(Done, "Codex"),
            flame(Quiet, "OpenCode"),
        ];
        assert_eq!(says(&mixed).as_deref(), Some("Codex is done"));
        assert_eq!(says(&mixed[..1]).as_deref(), Some("Claude is working"));
    }

    #[test]
    fn leaves_out_what_there_is_none_of() {
        let line = |doing: Option<&str>, changes| {
            let (doing, changes) = under_name(doing.map(str::to_string), changes)?;
            Some(doing + &changes)
        };
        assert_eq!(line(None, None), None);
        assert_eq!(line(None, Some(0)), None);
        assert_eq!(line(Some("pnpm dev"), Some(0)).as_deref(), Some("pnpm dev"));
        assert_eq!(line(None, Some(1)).as_deref(), Some("1 change"));
        let both = line(Some("Claude is working"), Some(5));
        assert_eq!(both.as_deref(), Some("Claude is working · 5 changes"));
    }

    #[test]
    fn glows_up_and_down() {
        let mut glow = Glow::default();
        // Still, unless it's running: with motion reduced, a flame is lit.
        assert_eq!(glow.opacity(), 1.);
        glow.task = Some(Task::ready(()));
        let mut last = glow.opacity();
        for step in 1..=2 * GLOW_STEPS {
            glow.step = step;
            let now = glow.opacity();
            assert!((0.55..=1.).contains(&now));
            assert_eq!(now > last, step <= GLOW_STEPS, "{step}");
            last = now;
        }
    }
}
