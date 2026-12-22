//! The project settings dialog, as drawn: a title that stays, a section for
//! each setting, which scroll if the window is short, and what the last
//! action did, which stays too.

use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};

use super::{
    Modal, Workspace, branch_dropdown, button, code_box, danger_button, icon_button, names_box,
    outlined_button, plural, scrolling,
};
use crate::icons::Icon;
use crate::shared_files::ShareMode;
use crate::{git, theme, worktree_include};

/// How many of `.worktreeinclude`'s patterns are shown; the file has the rest.
const PATTERNS_SHOWN: usize = 5;

/// A setting's name and what it does in a line, with its button beside them.
fn heading(
    title: &'static str,
    about: impl Into<SharedString>,
    action: Option<AnyElement>,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(div().text_color(theme::muted()).child(about.into())),
        )
        .children(action)
}

/// A part of the dialog, with a line above it.
fn section() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap_2()
        .py_3()
        .border_t_1()
        .border_color(theme::border())
}

impl Workspace {
    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(Modal::Settings {
            project,
            input,
            base,
            focus,
            include,
            error,
            note,
            unlink,
            scroll,
            ..
        }) = &self.modal
        else {
            return div().into_any_element();
        };
        let name = self
            .project(project)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let files = self
            .config
            .project(project)
            .map(|p| p.shared_files.clone())
            .unwrap_or_default();

        // Empty while it's detected, so this says what was. It's empty too
        // when the picked one is gone, so what goes back to detecting is a
        // button of its own, not the dropdown's ×, which needs one in it.
        let picked = self
            .config
            .project(project)
            .and_then(|p| p.base_branch.clone());
        let detected = self.project(project).and_then(|p| p.base.as_ref());
        let detect = picked.is_some().then(|| {
            let root = project.clone();
            outlined_button("detect-base", "Use Detected")
                .debug_selector(|| "detect-base".into())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.detect_base_branch(&root, window, cx)
                }))
                .into_any_element()
        });
        let placeholder = match (&picked, detected) {
            (Some(picked), _) => git::short_ref(picked).to_string(),
            (None, Some(detected)) => format!("{} (detected)", git::short_ref(detected)),
            (None, None) => "Pick a branch".into(),
        };
        let base = section()
            .child(heading(
                "Base branch",
                "New worktrees start from this branch.",
                detect,
            ))
            .child(
                div()
                    .debug_selector(|| "base-branch".into())
                    .child(branch_dropdown(base, placeholder)),
            );

        let edit = match include {
            Ok(None) => format!("Create {}", worktree_include::FILE),
            _ => format!("Edit {}", worktree_include::FILE),
        };
        let root = project.clone();
        let copied = section()
            .child(heading(
                "Copied files",
                "Each new worktree gets its own copy of these files.",
                Some(
                    outlined_button("edit-include", edit)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_worktree_include(&root, window, cx)
                        }))
                        .into_any_element(),
                ),
            ))
            .map(|el| match include {
                Ok(Some(patterns)) if !patterns.is_empty() => {
                    el.child(names_box(patterns, PATTERNS_SHOWN))
                }
                Ok(_) => el.child(div().text_color(theme::faint()).child("None yet.")),
                Err(error) => el.child(div().text_color(theme::red()).child(error.clone())),
            });

        let linked = section()
            .child(heading(
                "Linked files",
                "All worktrees share one copy of these files.",
                None,
            ))
            .children(files.into_iter().enumerate().map(|(ix, file)| {
                let (root, path) = (project.clone(), file.path.clone());
                code_box()
                    .id(("shared", ix))
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().child(file.path))
                    // Saved before copies moved to .worktreeinclude: still copied.
                    .when(file.mode == ShareMode::Copy, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .font_family(theme::UI_FONT)
                                .text_color(theme::yellow())
                                .child(format!("Copied: move it to {}", worktree_include::FILE)),
                        )
                    })
                    .child(icon_button(("unshare", ix), Icon::X, None).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.remove_shared_file(&root, &path, cx)
                        }),
                    ))
            }))
            .when_some(unlink.as_ref(), |el, (path, links)| {
                el.child(self.render_unlink(path, links.len(), project.clone(), cx))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| "linked-file".into())
                            .flex_1()
                            .min_w_0()
                            .child(input.clone()),
                    )
                    .child(
                        outlined_button("add-shared", "Add")
                            .on_click(cx.listener(|this, _, _, cx| this.add_shared_file(cx))),
                    ),
            );

        let root = project.clone();
        let existing = section().child(heading(
            "Existing worktrees",
            "Add the files above to worktrees you already have.",
            Some(
                outlined_button("apply-shared", "Add Files")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apply_shared_files_everywhere(&root, cx)
                    }))
                    .into_any_element(),
            ),
        ));
        let root = project.clone();
        let clean_up = section().child(heading(
            "Clean up",
            "Delete worktrees and branches you're done with.",
            Some(
                outlined_button("clean-up", "Clean Up…")
                    .debug_selector(|| "clean-up".into())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_clean_up(root.clone(), window, cx)
                    }))
                    .into_any_element(),
            ),
        ));
        let root = project.clone();
        let remove = section().child(heading(
            "Remove project",
            "Only removes it from Heatblast. Your files aren't deleted.",
            Some(
                danger_button("remove-project", "Remove…")
                    .border_1()
                    .border_color(theme::border())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.remove_project(&root, window, cx)
                    }))
                    .into_any_element(),
            ),
        ));

        // The last thing that happened, wherever it's scrolled to.
        let said = match (error, note) {
            (Some(error), _) => Some((error.clone(), theme::red())),
            (None, Some(note)) => Some((note.clone(), theme::text())),
            (None, None) => None,
        };
        div()
            .track_focus(focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_modal(window, cx);
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(format!("{name} settings")),
                    )
                    .child(
                        icon_button("close-settings", Icon::X, None).on_click(
                            cx.listener(|this, _, window, cx| this.close_modal(window, cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .pb_3()
                    .text_xs()
                    .text_color(theme::faint())
                    .truncate()
                    .child(crate::paths::display(project)),
            )
            // Above what scrolls, which would cut its dropdown off.
            .child(base)
            .child(scrolling(
                scroll,
                div()
                    .id("settings")
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    .child(copied)
                    .child(linked)
                    .child(existing)
                    .child(clean_up)
                    .child(remove),
            ))
            .when_some(said, |el, (text, color)| {
                el.child(
                    div()
                        .id("settings-note")
                        .flex_none()
                        .max_h(px(80.))
                        .overflow_y_scroll()
                        .pt_3()
                        .border_t_1()
                        .border_color(theme::border())
                        .text_color(color)
                        .child(text),
                )
            })
            .into_any_element()
    }

    /// The offer to remove a file's links, once it's no longer linked.
    fn render_unlink(
        &self,
        path: &str,
        worktrees: usize,
        root: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .child(format!(
                "{path} is still linked in {}.",
                plural(worktrees, "worktree")
            ))
            .child(
                div()
                    .text_color(theme::muted())
                    .child("Remove the links too? The original file isn't deleted."),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(button("keep-links", "Keep Links").on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(Modal::Settings { unlink, .. }) = &mut this.modal {
                                *unlink = None;
                            }
                            cx.notify();
                        },
                    )))
                    .child(
                        danger_button("remove-links", "Remove Links")
                            .border_1()
                            .border_color(theme::border())
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.remove_links(&root, cx)),
                            ),
                    ),
            )
    }
}
