//! The welcome in the middle of the window while no worktree is selected:
//! how Heatblast works, in three steps, and a button to start.

use std::sync::{Arc, LazyLock};

use gpui::{
    AnyElement, Context, FontWeight, Image, ImageFormat, SharedString, div, img, prelude::*, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};

use super::{AddProject, NewWorktree, Workspace, shortcut};
use crate::icons::Icon;
use crate::theme;

/// The logo's flame, small. `scripts/make-icon.sh` makes it.
static MARK: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../assets/logo/heatblast-mark.png").to_vec(),
    ))
});

const REPOSITORY: &str = "https://github.com/biraj21/heatblast";

const STEPS: [(&str, &str); 3] = [
    (
        "Add your projects",
        "As many Git repositories as you like, or a folder of them.",
    ),
    (
        "Create worktrees in each",
        "One per feature or fix: a branch in its own folder.",
    ),
    (
        "Open terminals in every worktree",
        "Agents, dev servers, anything, all running at once.",
    ),
];

impl Workspace {
    pub(super) fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("welcome")
            .debug_selector(|| "welcome".into())
            // Tab comes here first, before the sidebar's rows.
            .tab_group()
            .tab_index(-1)
            .tab_stop(false)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .p_6()
            // In a short window the steps scroll and the buttons stay, so
            // there's always one to see, and Tab never goes to a hidden one.
            .child(
                div()
                    .id("welcome-steps")
                    .w_full()
                    .flex_shrink(1.)
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(render_first_steps().flex_none()),
            )
            .child(self.render_welcome_buttons(cx))
            .child(div().flex_none().pt_2().child(star_link()))
            .into_any_element()
    }

    /// Adding a project, and once there's one, the step after it. With
    /// several, which one a new worktree would be in is a guess, so that's
    /// left to the + beside each.
    fn render_welcome_buttons(&self, cx: &mut Context<Self>) -> gpui::Div {
        let one = self.projects.iter().filter(|p| !p.is_folder()).count() == 1;
        div()
            .flex_none()
            .max_w_full()
            .flex()
            .flex_wrap()
            .justify_center()
            .gap_2()
            .when(one, |el| {
                el.child(
                    action("welcome-new-worktree", "New worktree", "N", true).on_click(
                        |_, window, cx| window.dispatch_action(Box::new(NewWorktree), cx),
                    ),
                )
            })
            .child(
                action("welcome-add-project", "Add project", "O", !one).on_click(
                    cx.listener(|this, _, window, cx| this.add_project(&AddProject, window, cx)),
                ),
            )
    }
}

fn render_first_steps() -> gpui::Div {
    column()
        .child(img(MARK.clone()).flex_none().w(px(42.)).h(px(56.)))
        .child(heading(
            "Welcome to Heatblast",
            "All your projects, worktrees and agents in one window.",
        ))
        .child(
            div()
                .max_w_full()
                .flex()
                .flex_col()
                .gap_4()
                .py_2()
                .children(STEPS.iter().enumerate().map(|(ix, (title, detail))| {
                    div()
                        .flex()
                        .items_start()
                        .gap_3()
                        .child(
                            div()
                                .flex_none()
                                .size(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(theme::selected())
                                .text_xs()
                                .child((ix + 1).to_string()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(*title)
                                .child(div().text_color(theme::muted()).child(*detail)),
                        )
                })),
        )
}

/// Fainter than the rest: it's there for whoever looks, and never competes
/// with what gets someone started.
fn star_link() -> impl IntoElement {
    Button::new("welcome-star")
        .debug_selector(|| "welcome-star".into())
        .ghost()
        .small()
        .icon(gpui_component::Icon::empty().path(Icon::Star.path()))
        .label("Star on GitHub")
        .text_color(theme::faint())
        .on_click(|_, _, cx| cx.open_url(REPOSITORY))
}

fn column() -> gpui::Div {
    div()
        .w_full()
        .max_w(px(400.))
        .flex()
        .flex_col()
        .items_center()
        .gap_4()
}

fn heading(title: &'static str, detail: &'static str) -> gpui::Div {
    div()
        .max_w_full()
        .flex()
        .flex_col()
        .gap_1()
        .text_center()
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(div().text_color(theme::muted()).child(detail))
}

/// A button that says its shortcut, so the next time needs no button.
fn action(id: &'static str, label: &str, key: &str, primary: bool) -> Button {
    Button::new(id)
        .debug_selector(|| id.into())
        .label(SharedString::from(format!("{label}  {}", shortcut(key))))
        .when(primary, |button| button.primary())
        .small()
}
