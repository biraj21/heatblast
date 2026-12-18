//! Turns the colours a program asks for into colours on screen.
//!
//! Programs name colours three ways: one of 16 named ANSI colours, an index
//! into a 256-colour table, or an exact RGB value. Programs can also change
//! the palette with escape codes, which `Term` records as overrides.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui::{Hsla, Rgba};

use crate::theme;

/// The 16 ANSI colours: normal, then bright.
const ANSI: [u32; 16] = [
    0x1d1f23, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf, //
    0x5c6370, 0xef7c86, 0xa8d68b, 0xf0cc8b, 0x74bdf7, 0xd38aea, 0x6ecdd8, 0xe6e8ec,
];

fn rgb(hex: u32) -> Rgb {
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
        0..=15 => rgb(ANSI[index]),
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
        i if i == NamedColor::Background as usize => rgb(theme::TERMINAL_BG),
        i if i == NamedColor::Cursor as usize => rgb(theme::TERMINAL_CURSOR),
        _ => rgb(theme::TERMINAL_FG),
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

pub fn dim(color: Rgb) -> Rgb {
    let scale = |v: u8| (v as f32 * 0.66) as u8;
    Rgb {
        r: scale(color.r),
        g: scale(color.g),
        b: scale(color.b),
    }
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
        assert_eq!(default_color(1), rgb(0xe06c75));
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
            rgb(0xe06c75)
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
}
