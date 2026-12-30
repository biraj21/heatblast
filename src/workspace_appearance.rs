//! The app's own settings: its theme, and the font of terminals and code. A
//! small menu over the button at the bottom left, so nothing moves to make
//! room for it. Picking one puts it on at once. The version is below them,
//! and an update, when there's one, is a button beside the menu's.

use gpui::{
    AnyElement, App, Context, FocusHandle, KeyDownEvent, SharedString, Window, div, prelude::*, px,
};

use super::{Modal, Workspace, button, icon_button, outlined_button, shortcut_plain};
use crate::editor;
use crate::icons::Icon;
use crate::theme::{self, MonoFont, Theme};
use crate::updates;

/// How tall the button's row is at the bottom of the sidebar.
const BUTTON_ROW: f32 = 40.;

impl Workspace {
    /// Puts the config's theme and font on, everywhere.
    pub(super) fn apply_appearance(&mut self, cx: &mut Context<Self>) {
        let changed = theme::current() != self.config.theme;
        theme::set(self.config.theme, self.config.font);
        editor::apply_theme(cx);
        if changed {
            for terminal in self.sessions.values().flat_map(|s| s.terminals()) {
                terminal.read(cx).theme_changed();
            }
        }
        cx.set_window_appearance(Some(self.config.theme.window_appearance()));
        cx.refresh_windows();
    }

    /// Long lines in diffs may wrap elsewhere in another font.
    pub(super) fn font_changed(&mut self) {
        for session in self.sessions.values() {
            session.diff.scroll.remeasure();
            session.local.scroll.remeasure();
        }
    }

    pub(super) fn pick_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        if self.config.theme != theme {
            self.config.theme = theme;
            self.apply_appearance(cx);
            self.save_config(cx);
        }
    }

    pub(super) fn pick_font(&mut self, font: MonoFont, cx: &mut Context<Self>) {
        if self.config.font != font {
            self.config.font = font;
            self.font_changed();
            self.apply_appearance(cx);
            self.save_config(cx);
        }
    }

    /// Opens the settings, or closes them if they're open. A dialog that's
    /// open stays.
    pub(super) fn toggle_app_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.modal {
            Some(Modal::AppSettings { .. }) => self.close_modal(window, cx),
            Some(_) => {}
            None => {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                let on = Theme::ALL.iter().position(|t| *t == self.config.theme);
                self.open_modal(Modal::AppSettings {
                    focus,
                    row: on.unwrap_or(0),
                });
                cx.notify();
            }
        }
    }

    /// The arrow keys move through both lists, Return or Space picks, and
    /// Esc closes.
    fn app_settings_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Modal::AppSettings { row, .. }) = &mut self.modal else {
            return;
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "up" => *row = row.saturating_sub(1),
            "down" => *row = (*row + 1).min(Theme::ALL.len() + MonoFont::ALL.len() - 1),
            "enter" | "space" => {
                let row = *row;
                if let Some(theme) = Theme::ALL.get(row) {
                    self.pick_theme(*theme, cx);
                } else if let Some(font) = MonoFont::ALL.get(row - Theme::ALL.len()) {
                    self.pick_font(*font, cx);
                }
            }
            "escape" => self.close_modal(window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn render_settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = matches!(self.modal, Some(Modal::AppSettings { .. }));
        div()
            .flex_none()
            .h(px(BUTTON_ROW))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .child(
                icon_button("app-settings", Icon::Settings, None)
                    .debug_selector(|| "app-settings".into())
                    .when(open, |el| el.bg(theme::selected()))
                    .tooltip(|window, cx| {
                        let tip = format!("Settings ({})", shortcut_plain(","));
                        gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_app_settings(window, cx);
                    })),
            )
            .when_some(updates::on_offer(cx), |el, version| {
                el.child(
                    outlined_button("update", format!("Update to {version}"))
                        .debug_selector(|| "update".into())
                        .text_color(theme::accent())
                        .on_click(|_, _, cx| updates::check(cx)),
                )
            })
    }

    /// Which version this is, and a way to look for a newer one, unless this
    /// copy was built from source and can't update itself.
    fn render_version(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .h(px(32.))
            .flex()
            .items_center()
            .justify_between()
            .pl_2()
            .text_xs()
            .text_color(theme::muted())
            .child(
                div()
                    .debug_selector(|| "version".into())
                    .child(format!("Heatblast {}", updates::VERSION)),
            )
            .child(if updates::can_check(cx) {
                button("check-for-updates", "Check for Updates")
                    .text_xs()
                    .debug_selector(|| "check-for-updates".into())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                        updates::check(cx);
                    }))
                    .into_any_element()
            } else {
                div()
                    .pr_2()
                    .text_color(theme::faint())
                    .child("Built from source")
                    .into_any_element()
            })
    }

    pub(super) fn render_app_settings(
        &self,
        focus: &FocusHandle,
        at: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The mouse and the arrow keys move the same highlight, so there's
        // never one of each.
        let mut ix = 0;
        let mut row = |id, on, swatch, name| {
            let this_row = ix;
            ix += 1;
            row(id, on, swatch, name)
                .when(this_row == at, |el| el.bg(theme::hover()))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if let Some(Modal::AppSettings { row, .. }) = &mut this.modal
                        && *row != this_row
                    {
                        *row = this_row;
                        cx.notify();
                    }
                }))
        };
        let themes = Theme::ALL.map(|theme| {
            row(
                format!("theme-{}", theme.name()),
                self.config.theme == theme,
                Some(swatch(theme)),
                div().child(theme.name()),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.pick_theme(theme, cx)))
        });
        let fonts = MonoFont::ALL.map(|font| {
            row(
                format!("font-{}", font.name()),
                self.config.font == font,
                None,
                div().font_family(font.family()).child(font.name()),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.pick_font(font, cx)))
        });
        // A click anywhere else closes it, the button's included.
        div()
            .id("modal-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_click(cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
            .child(
                div()
                    .id("app-settings-menu")
                    .debug_selector(|| "app-settings-menu".into())
                    .track_focus(focus)
                    .on_key_down(cx.listener(Self::app_settings_key))
                    .absolute()
                    .left(px(8.))
                    .bottom(px(BUTTON_ROW + 4.))
                    .w(px(248.))
                    .p_2()
                    .rounded_lg()
                    .bg(theme::panel_bg())
                    .border_1()
                    .border_color(theme::border())
                    .shadow_lg()
                    .occlude()
                    .on_click(|_, _, cx: &mut App| cx.stop_propagation())
                    .child(heading("Theme"))
                    .children(themes)
                    .child(div().h(px(1.)).mt_2().mb_1().bg(theme::border()))
                    .child(heading("Code font"))
                    .children(fonts)
                    .child(div().h(px(1.)).mt_2().mb_1().bg(theme::border()))
                    .child(self.render_version(cx)),
            )
            .into_any_element()
    }
}

fn heading(title: &'static str) -> gpui::Div {
    div()
        .h(px(26.))
        .flex()
        .items_center()
        .px_2()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::muted())
        .child(title)
}

/// One to pick, with a tick if it's on.
fn row(
    id: String,
    on: bool,
    swatch: Option<gpui::Div>,
    name: gpui::Div,
) -> gpui::Stateful<gpui::Div> {
    let id = SharedString::from(id);
    div()
        .id(id.clone())
        .debug_selector(move || id.to_string())
        .h(px(32.))
        .flex()
        .items_center()
        .gap_2p5()
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .children(swatch)
        .child(name.flex_1().min_w_0().truncate())
        .when(on, |el| el.child(Icon::Check.view(theme::accent())))
}

/// A theme in small: its background, and two of its colours.
fn swatch(theme: Theme) -> gpui::Div {
    let palette = theme.palette();
    let dot = |color| div().size(px(6.)).rounded_full().bg(gpui::rgb(color));
    div()
        .flex_none()
        .w(px(30.))
        .h(px(18.))
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .rounded(px(4.))
        .border_1()
        .border_color(theme::faint())
        .bg(gpui::rgb(palette.app_bg))
        .child(dot(palette.accent))
        .child(dot(palette.green))
}
