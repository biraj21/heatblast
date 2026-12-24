//! Text cut off with an ellipsis when there's no room, whose whole text
//! shows in a tooltip on hover, but only when it is cut off.
//!
//! Whether it's cut off is only known once it's laid out, so a canvas
//! measures, as it's placed, the room the text has: all of the container,
//! less what's drawn after the text. It then asks the same question GPUI's
//! text asks itself, its line wrapper's `truncate_line`, for that room.
//! (The text's own box can't say: it shrinks to fit, so it looks full either
//! way. And measuring the shaped line disagrees near the edge, since it
//! counts kerning and the wrapper doesn't.)
//!
//! The tooltip is always there and decides when it opens: the whole text if
//! it was cut off when last drawn, otherwise a view that draws nothing.
//! (Adding the tooltip only once the text was known to be cut off didn't
//! work: a tooltip added to an element on a later frame never showed, for a
//! reason in GPUI's tooltip state that wasn't tracked down.)

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, AnyView, App, ElementId, Pixels, SharedString, Stateful, TextOverflow,
    TruncateFrom, Window, canvas, div, prelude::*,
};

/// Which labels were cut off when last drawn, by their key.
pub type Cut = Rc<RefCell<HashSet<SharedString>>>;

/// At most this many keys are kept. A label is forgotten only when it's
/// drawn whole again, so the commit subjects of a long history scrolled
/// past would pile up for good. Past this the set starts again: whatever
/// is on screen is measured again in the next frame anyway.
const KEPT: usize = 1024;

/// Notes whether the label `key` was cut off when just drawn.
fn note(cut: &mut HashSet<SharedString>, key: SharedString, now: bool) {
    if !now {
        cut.remove(&key);
        return;
    }
    if cut.len() >= KEPT && !cut.contains(&key) {
        cut.clear();
    }
    cut.insert(key);
}

/// The tooltip of text that isn't cut off.
struct Nothing;

impl Render for Nothing {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// `text`, truncated to fit the room it's given, known by `key` from one
/// frame to the next. `after` is drawn just after the text, with the width
/// it takes, gap included. Text styles set on the result reach the text.
pub fn label(
    id: impl Into<ElementId>,
    key: SharedString,
    text: SharedString,
    after: Option<(AnyElement, Pixels)>,
    cut: &Cut,
) -> Stateful<gpui::Div> {
    label_without_tooltip(key.clone(), text.clone(), after, cut)
        .id(id)
        .tooltip(tooltip(key, text, false, cut))
}

/// The tooltip of the label `key`: `whole`, while the label is cut off, or
/// `always`. For an element around a [`label_without_tooltip`], it has to
/// be there from the start, as above.
pub fn tooltip(
    key: SharedString,
    whole: SharedString,
    always: bool,
    cut: &Cut,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let cut = cut.clone();
    move |window, cx| {
        if always || cut.borrow().contains(&key) {
            let whole = whole.clone();
            gpui_component::tooltip::Tooltip::element(move |_, _| {
                div()
                    .debug_selector(|| "whole-text".into())
                    .child(whole.clone())
            })
            .build(window, cx)
        } else {
            cx.new(|_| Nothing).into()
        }
    }
}

/// As [`label`], for something larger to have the [`tooltip`].
pub fn label_without_tooltip(
    key: SharedString,
    text: SharedString,
    after: Option<(AnyElement, Pixels)>,
    cut: &Cut,
) -> gpui::Div {
    let after_width = after.as_ref().map(|(_, width)| *width).unwrap_or_default();
    let measure = {
        let (cut, text) = (cut.clone(), text.clone());
        canvas(
            move |bounds, window, cx| {
                let style = window.text_style();
                let size = style.font_size.to_pixels(window.rem_size());
                let affix = match &style.text_overflow {
                    Some(TextOverflow::Truncate(affix)) => affix.clone(),
                    _ => "…".into(),
                };
                let room = bounds.size.width - after_width;
                let runs = [style.to_run(text.len())];
                let (shown, _) = cx
                    .text_system()
                    .line_wrapper(style.font(), size)
                    .truncate_line(text.clone(), room, &affix, &runs, TruncateFrom::End);
                note(&mut cut.borrow_mut(), key, shown != text);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    };
    div()
        .relative()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .child(measure)
        .child(div().min_w_0().truncate().child(text))
        .children(after.map(|(element, _)| element))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_labels_kept_are_bounded() {
        let mut cut = HashSet::new();
        for i in 0..KEPT * 3 {
            note(&mut cut, format!("commit {i}").into(), true);
            assert!(cut.len() <= KEPT);
        }
        // The one just drawn is always known.
        assert!(cut.contains(&SharedString::from(format!("commit {}", KEPT * 3 - 1))));
        note(&mut cut, "whole".into(), true);
        note(&mut cut, "whole".into(), false);
        assert!(!cut.contains("whole"));
    }
}
