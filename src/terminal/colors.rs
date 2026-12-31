//! Turns the colours a program asks for into colours on screen.
//!
//! Programs name colours three ways: one of 16 named ANSI colours, an index
//! into a 256-colour table, or an exact RGB value. Programs can also change
//! the palette with escape codes, which `Term` records as overrides.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui::{Hsla, Rgba};

use crate::theme;

pub fn rgb(hex: u32) -> Rgb {
    Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

/// The colour at `index` in the 256-colour table, before any overrides.
/// Indexes 256 and up are the special foreground, background and cursor.
pub fn default_color(index: usize) -> Rgb {
    match index {
        0..=15 => rgb(theme::palette().ansi[index]),
        16..=231 => {
            // A 6×6×6 colour cube.
            let i = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
            Rgb {
                r: level(i / 36),
                g: level((i / 6) % 6),
                b: level(i % 6),
            }
        }
        232..=255 => {
            let v = (8 + (index - 232) * 10) as u8;
            Rgb { r: v, g: v, b: v }
        }
        i if i == NamedColor::Background as usize => rgb(theme::palette().terminal_bg),
        // The cursor is the text's colour.
        _ => rgb(theme::palette().terminal_fg),
    }
}

/// The colour at `index`, with a program's override if it set one.
pub fn lookup(colors: &Colors, index: usize) -> Rgb {
    colors[index].unwrap_or_else(|| default_color(index))
}

pub fn resolve(color: Color, colors: &Colors) -> Rgb {
    match color {
        Color::Spec(rgb) => rgb,
        Color::Indexed(index) => lookup(colors, index as usize),
        Color::Named(named) => {
            let index = named as usize;
            match named {
                NamedColor::DimForeground => dim(lookup(colors, NamedColor::Foreground as usize)),
                NamedColor::BrightForeground => lookup(colors, NamedColor::Foreground as usize),
                NamedColor::DimBlack
                | NamedColor::DimRed
                | NamedColor::DimGreen
                | NamedColor::DimYellow
                | NamedColor::DimBlue
                | NamedColor::DimMagenta
                | NamedColor::DimCyan
                | NamedColor::DimWhite => {
                    dim(lookup(colors, index - NamedColor::DimBlack as usize))
                }
                _ => lookup(colors, index),
            }
        }
    }
}

/// Fainter: a third of the way to black, or in a light theme to its
/// background, where darker would stand out more.
pub fn dim(color: Rgb) -> Rgb {
    let toward = if theme::current().is_light() {
        rgb(theme::palette().terminal_bg)
    } else {
        rgb(0)
    };
    let mix = |v: u8, to: u8| (v as f32 * 0.66 + to as f32 * 0.34) as u8;
    Rgb {
        r: mix(color.r, toward.r),
        g: mix(color.g, toward.g),
        b: mix(color.b, toward.b),
    }
}

/// Where `color` is in the palette, unless it's an exact RGB value.
fn palette_index(color: Color) -> Option<usize> {
    match color {
        Color::Named(named) => Some(named as usize),
        Color::Indexed(index) => Some(index as usize),
        Color::Spec(_) => None,
    }
}

/// Whether the theme decides how `color` looks, rather than the program,
/// which can also set what a palette colour is.
pub fn is_themes(color: Color, colors: &Colors) -> bool {
    // 16 to 255 are the same in every theme.
    palette_index(color)
        .is_some_and(|index| !(16..=255).contains(&index) && colors[index].is_none())
}

/// Whether text might need [`readable`]: on a background of its own in a
/// light theme, or anywhere if a program changed the terminal's background
/// (`OSC 11`), which the theme's colours weren't chosen for. Reversed text
/// is drawn in that background's colour, so it's not only plain text.
pub fn may_clash(on_terminals_background: bool, colors: &Colors) -> bool {
    let changed = colors[NamedColor::Background as usize].is_some();
    changed || (theme::current().is_light() && !on_terminals_background)
}

/// Whether a program hides its text by asking for the same colour twice.
/// Two colours that only look the same don't count: a light theme's black
/// is the colour of its text.
pub fn hides(text: Color, on: Color) -> bool {
    match (palette_index(text), palette_index(on)) {
        (Some(text), Some(on)) => text == on,
        _ => text == on,
    }
}

/// `text`, or the theme's own text or background colour where `text` can't
/// be read on `on`. Programs pick their pairs for dark terminals, such as
/// black on green, but a light theme's green has to be dark, to be read as
/// text on white.
pub fn readable(text: Rgb, on: Rgb) -> Rgb {
    /// Just past black on white in Heatblast Light, which is hard to read,
    /// and short of colours on the selection, which should stay.
    const ENOUGH: f32 = 3.2;
    if contrast(text, on) >= ENOUGH {
        return text;
    }
    let (fg, bg) = (
        rgb(theme::palette().terminal_fg),
        rgb(theme::palette().terminal_bg),
    );
    if contrast(fg, on) > contrast(bg, on) {
        fg
    } else {
        bg
    }
}

fn contrast(a: Rgb, b: Rgb) -> f32 {
    let hex = |c: Rgb| (c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32;
    theme::contrast(hex(a), hex(b))
}

pub fn to_hsla(color: Rgb) -> Hsla {
    Rgba {
        r: color.r as f32 / 255.,
        g: color.g as f32 / 255.,
        b: color.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_256_colour_table() {
        assert_eq!(default_color(1), rgb(theme::palette().ansi[1]));
        assert_eq!(default_color(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            default_color(231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(default_color(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(default_color(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            default_color(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
    }

    #[test]
    fn programs_can_override_the_palette() {
        let mut colors = Colors::default();
        assert_eq!(
            resolve(Color::Named(NamedColor::Red), &colors),
            rgb(theme::palette().ansi[1])
        );
        colors[NamedColor::Red as usize] = Some(rgb(0x123456));
        assert_eq!(
            resolve(Color::Named(NamedColor::Red), &colors),
            rgb(0x123456)
        );
        assert_eq!(
            resolve(Color::Named(NamedColor::DimRed), &colors),
            dim(rgb(0x123456))
        );
        assert_eq!(resolve(Color::Indexed(1), &colors), rgb(0x123456));
    }

    /// In a light theme, any of the 16 colours can be read on any other, as
    /// `\e[30;42m` in htop's header; what could be read already is left.
    #[test]
    fn any_colour_reads_on_any_other_in_light_themes() {
        for theme in theme::Theme::ALL.into_iter().filter(|t| t.is_light()) {
            theme::set(theme, Default::default());
            for on in 0..16 {
                let on = default_color(on);
                for text in 0..16 {
                    let text = default_color(text);
                    let shown = readable(text, on);
                    if contrast(text, on) >= 4. {
                        assert_eq!(shown, text);
                    } else {
                        assert!(contrast(shown, on) >= 3., "{}: {on:?}", theme.name());
                    }
                }
            }
        }
        theme::set(Default::default(), Default::default());
    }

    /// `\e[39;40m`, plain text on black, is one colour in a light theme and
    /// has to be told from `\e[30;40m`, which hides text on purpose.
    #[test]
    fn only_the_same_colour_asked_for_twice_hides_text() {
        let (plain, black) = (
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Black),
        );
        assert!(!hides(plain, black));
        assert!(hides(black, black));
        assert!(hides(Color::Indexed(0), black));
        for theme in theme::Theme::ALL.into_iter().filter(|t| t.is_light()) {
            theme::set(theme, Default::default());
            let colors = Colors::default();
            let on = resolve(black, &colors);
            let shown = readable(resolve(plain, &colors), on);
            assert!(contrast(shown, on) >= 3., "{}", theme.name());
        }
        theme::set(Default::default(), Default::default());
    }

    /// A palette colour a program set is its own choice, like an exact one,
    /// so two it made the same stay the same.
    #[test]
    fn a_colour_the_program_set_isnt_the_themes() {
        let mut colors = Colors::default();
        for color in [
            Color::Named(NamedColor::Red),
            Color::Indexed(1),
            Color::Named(NamedColor::Foreground),
        ] {
            assert!(is_themes(color, &colors), "{color:?}");
        }
        assert!(!is_themes(Color::Indexed(196), &colors));
        assert!(!is_themes(Color::Spec(rgb(0xff0000)), &colors));
        colors[NamedColor::Red as usize] = Some(rgb(0x123456));
        colors[NamedColor::Foreground as usize] = Some(rgb(0x123456));
        for color in [
            Color::Named(NamedColor::Red),
            Color::Indexed(1),
            Color::Named(NamedColor::Foreground),
        ] {
            assert!(!is_themes(color, &colors), "{color:?}");
        }
    }

    /// A program that changes only the terminal's background, to one as dark
    /// as a light theme's text or as light as a dark theme's, leaves plain
    /// text readable.
    #[test]
    fn plain_text_reads_on_a_background_a_program_set() {
        let plain = Color::Named(NamedColor::Foreground);
        for theme in theme::Theme::ALL {
            theme::set(theme, Default::default());
            let mut colors = Colors::default();
            assert!(!may_clash(true, &colors), "{}", theme.name());
            let on = rgb(theme::palette().terminal_fg);
            colors[NamedColor::Background as usize] = Some(on);
            assert!(may_clash(true, &colors) && is_themes(plain, &colors));
            // Reversed, it's the background's colour on the text's.
            assert!(may_clash(false, &colors));
            let shown = readable(resolve(plain, &colors), on);
            assert!(contrast(shown, on) >= 3., "{}", theme.name());
        }
        theme::set(Default::default(), Default::default());
    }

    /// Dim text is nearer the background than plain text, in light themes
    /// too.
    #[test]
    fn dim_is_fainter_in_every_theme() {
        for theme in theme::Theme::ALL {
            theme::set(theme, theme::MonoFont::default());
            let palette = theme.palette();
            let (text, bg) = (rgb(palette.terminal_fg), rgb(palette.terminal_bg));
            let from_bg = |c: Rgb| (c.g as i32 - bg.g as i32).abs();
            assert!(from_bg(dim(text)) < from_bg(text), "{}", theme.name());
        }
        theme::set(theme::Theme::default(), theme::MonoFont::default());
    }
}
