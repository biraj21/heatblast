//! Colours and fonts for the whole app, in one place: the five themes, the
//! two fonts code is shown in, and which of them are on.

use std::borrow::Cow;
use std::cell::Cell;

use gpui::{Hsla, WindowAppearance, rgb, rgba};
use serde::{Deserialize, Serialize};

/// A monospace font every platform has.
const SYSTEM_MONO: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "DejaVu Sans Mono"
};

/// The interface's own font, GPUI's default: for text in a monospace
/// view that isn't code, such as the diff's buttons.
pub const UI_FONT: &str = ".SystemUIFont";

/// Draws the icons shell prompts and tools use, from Nerd Fonts, whichever
/// font the terminal is in. Only that: its letters are the regular weight.
pub const TERMINAL_ICON_FONT: &str = "JetBrainsMonoNL Nerd Font Mono";

/// The fonts that come with the app. "NL" is JetBrains Mono without
/// ligatures: in a terminal or a diff, `!=` stays the two characters it is.
pub fn bundled_fonts() -> Vec<Cow<'static, [u8]>> {
    [
        &include_bytes!("../assets/fonts/jetbrains-mono-nl/JetBrainsMonoNL-Regular.ttf")[..],
        &include_bytes!("../assets/fonts/jetbrains-mono-nl/JetBrainsMonoNL-Bold.ttf")[..],
        &include_bytes!("../assets/fonts/jetbrains-mono-nl/JetBrainsMonoNL-Italic.ttf")[..],
        &include_bytes!("../assets/fonts/jetbrains-mono-nl/JetBrainsMonoNL-BoldItalic.ttf")[..],
        &include_bytes!(
            "../assets/fonts/jetbrains-mono-nl-nerd-font/JetBrainsMonoNLNerdFontMono-Regular.ttf"
        )[..],
    ]
    .map(Cow::Borrowed)
    .to_vec()
}

/// The font of terminals, the editor and diffs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MonoFont {
    #[default]
    JetbrainsMono,
    /// The platform's own, such as Menlo.
    System,
}

impl MonoFont {
    pub const ALL: [Self; 2] = [Self::JetbrainsMono, Self::System];

    pub fn name(self) -> &'static str {
        match self {
            Self::JetbrainsMono => "JetBrains Mono",
            Self::System => SYSTEM_MONO,
        }
    }

    /// What the font calls itself.
    pub fn family(self) -> &'static str {
        match self {
            Self::JetbrainsMono => "JetBrains Mono NL",
            Self::System => SYSTEM_MONO,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    HeatblastDark,
    HeatblastLight,
    /// The default up to 0.3.1, when it was called Heatblast Dark.
    OneDark,
    CatppuccinMocha,
    CatppuccinLatte,
}

impl Theme {
    pub const ALL: [Self; 5] = [
        Self::HeatblastDark,
        Self::HeatblastLight,
        Self::OneDark,
        Self::CatppuccinMocha,
        Self::CatppuccinLatte,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::HeatblastDark => "Heatblast Dark",
            Self::HeatblastLight => "Heatblast Light",
            Self::OneDark => "One Dark",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::CatppuccinLatte => "Catppuccin Latte",
        }
    }

    pub fn is_light(self) -> bool {
        matches!(self, Self::HeatblastLight | Self::CatppuccinLatte)
    }

    /// For what the system draws: the title bar and its dialogs.
    pub fn window_appearance(self) -> WindowAppearance {
        if self.is_light() {
            WindowAppearance::Light
        } else {
            WindowAppearance::Dark
        }
    }

    pub fn palette(self) -> &'static Palette {
        match self {
            Self::HeatblastDark => &HEATBLAST_DARK,
            Self::HeatblastLight => &HEATBLAST_LIGHT,
            Self::OneDark => &ONE_DARK,
            Self::CatppuccinMocha => &CATPPUCCIN_MOCHA,
            Self::CatppuccinLatte => &CATPPUCCIN_LATTE,
        }
    }
}

/// A theme's colours, as `0xRRGGBB`; those that let what's under them
/// through end in their opacity, as `0xRRGGBBAA`.
pub struct Palette {
    pub app_bg: u32,
    pub sidebar_bg: u32,
    pub panel_bg: u32,
    pub border: u32,
    pub hover: u32,
    pub selected: u32,
    pub text: u32,
    pub muted: u32,
    pub faint: u32,
    pub accent: u32,
    pub green: u32,
    pub yellow: u32,
    pub red: u32,
    /// An agent's flame: orange, whatever the accent is.
    pub flame: u32,
    pub added_bg: u32,
    pub removed_bg: u32,
    pub added_word_bg: u32,
    pub removed_word_bg: u32,
    pub hunk_bg: u32,
    pub overlay: u32,
    pub syntax_keyword: u32,
    pub syntax_comment: u32,
    pub syntax_cyan: u32,
    pub syntax_number: u32,
    pub terminal_bg: u32,
    /// Its text and its cursor.
    pub terminal_fg: u32,
    pub terminal_selection: u32,
    pub find_match: u32,
    pub terminal_find_current: u32,
    pub editor_find_selection: u32,
    /// The 16 colours programs name: normal, then bright.
    pub ansi: [u32; 16],
}

/// The logo's flame on warm charcoal. Orange is the accent, so numbers in
/// code, orange in most themes, are a pale clay here, and red leans to pink.
const HEATBLAST_DARK: Palette = Palette {
    app_bg: 0x161412,
    sidebar_bg: 0x1c1917,
    panel_bg: 0x231f1b,
    border: 0x332c27,
    hover: 0x29231f,
    selected: 0x3a2e26,
    text: 0xe6dfd8,
    muted: 0xa89d93,
    faint: 0x736960,
    accent: 0xff8a3d,
    green: 0xa8c77e,
    yellow: 0xf0c674,
    red: 0xf07178,
    flame: 0xff8a3d,
    added_bg: 0xa8c77e1f,
    removed_bg: 0xf071781f,
    added_word_bg: 0xa8c77e4d,
    removed_word_bg: 0xf0717855,
    hunk_bg: 0xff8a3d14,
    overlay: 0x000000a0,
    syntax_keyword: 0xd8a0d0,
    syntax_comment: 0x948a80,
    syntax_cyan: 0x82c4bc,
    syntax_number: 0xe3a88a,
    terminal_bg: 0x100e0c,
    terminal_fg: 0xe6dfd8,
    terminal_selection: 0x4a3a2e,
    find_match: 0x5c4a1e,
    terminal_find_current: 0xa86b12,
    editor_find_selection: 0xc2926f4d,
    ansi: [
        0x2a2420, 0xf07178, 0xa8c77e, 0xf0c674, 0x82aee0, 0xd8a0d0, 0x82c4bc, 0xc4bab0, //
        0x73685f, 0xf78b91, 0xbad892, 0xf8d58f, 0x9cc1ec, 0xe6b6df, 0x9ad6ce, 0xf2ece6,
    ],
};

/// Atom's One Dark colours, on a darker background than Atom's.
const ONE_DARK: Palette = Palette {
    app_bg: 0x15161a,
    sidebar_bg: 0x1b1c21,
    panel_bg: 0x202227,
    border: 0x2c2e35,
    hover: 0x25272e,
    selected: 0x2f333d,
    text: 0xd5d7dd,
    muted: 0x8b8f9a,
    faint: 0x5c606b,
    accent: 0x61afef,
    green: 0x98c379,
    yellow: 0xe5c07b,
    red: 0xe06c75,
    flame: 0xd19a66,
    added_bg: 0x98c3791f,
    removed_bg: 0xe06c751f,
    added_word_bg: 0x98c37955,
    removed_word_bg: 0xe06c7555,
    hunk_bg: 0x61afef14,
    overlay: 0x000000a0,
    syntax_keyword: 0xc678dd,
    syntax_comment: 0x7f848e,
    syntax_cyan: 0x56b6c2,
    syntax_number: 0xd19a66,
    terminal_bg: 0x0e0f12,
    terminal_fg: 0xd5d7dd,
    terminal_selection: 0x3a4250,
    find_match: 0x5c4a1e,
    terminal_find_current: 0xa86b12,
    editor_find_selection: 0x90a9ce4d,
    ansi: [
        0x1d1f23, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf, //
        0x5c6370, 0xef7c86, 0xa8d68b, 0xf0cc8b, 0x74bdf7, 0xd38aea, 0x6ecdd8, 0xe6e8ec,
    ],
};

/// The same flame on warm paper, its orange burnt dark enough to read. Its
/// terminal's "white" is a grey: programs write text in it, and white on
/// white couldn't be read.
const HEATBLAST_LIGHT: Palette = Palette {
    app_bg: 0xfdfaf6,
    sidebar_bg: 0xf7f0e8,
    panel_bg: 0xfffdfa,
    border: 0xe8dccf,
    hover: 0xf1e5d8,
    selected: 0xfadcc4,
    text: 0x2e241d,
    muted: 0x6e5f53,
    faint: 0x958678,
    accent: 0xc2410c,
    green: 0x4a7020,
    yellow: 0x8a5c00,
    red: 0xb4233f,
    flame: 0xc2410c,
    added_bg: 0x4a70201c,
    removed_bg: 0xb4233f18,
    added_word_bg: 0x4a702045,
    removed_word_bg: 0xb4233f3d,
    hunk_bg: 0xc2410c12,
    overlay: 0x00000059,
    syntax_keyword: 0x8c3a84,
    syntax_comment: 0x7a6c60,
    syntax_cyan: 0x17706a,
    syntax_number: 0x9a4f38,
    terminal_bg: 0xfffdfa,
    terminal_fg: 0x2e241d,
    terminal_selection: 0xf7d9bf,
    find_match: 0xf9e2a0,
    terminal_find_current: 0xf2b63d,
    editor_find_selection: 0xe4700f3d,
    ansi: [
        0x2e241d, 0xb4233f, 0x4a7020, 0x8a5c00, 0x2f66a8, 0x8c3a84, 0x17706a, 0x7a6c60, //
        0x6e5f53, 0x9c1b34, 0x3c5d18, 0x744c00, 0x255590, 0x762f70, 0x105c57, 0x958678,
    ],
};

/// <https://github.com/catppuccin/catppuccin> (MIT), as published.
const CATPPUCCIN_MOCHA: Palette = Palette {
    app_bg: 0x1e1e2e,
    sidebar_bg: 0x181825,
    panel_bg: 0x242437,
    border: 0x313244,
    hover: 0x28283b,
    selected: 0x313244,
    text: 0xcdd6f4,
    muted: 0xa6adc8,
    faint: 0x6c7086,
    accent: 0x89b4fa,
    green: 0xa6e3a1,
    yellow: 0xf9e2af,
    red: 0xf38ba8,
    flame: 0xfab387,
    added_bg: 0xa6e3a11f,
    removed_bg: 0xf38ba81f,
    added_word_bg: 0xa6e3a14d,
    removed_word_bg: 0xf38ba84d,
    hunk_bg: 0x89b4fa14,
    overlay: 0x000000a0,
    syntax_keyword: 0xcba6f7,
    syntax_comment: 0x9399b2,
    syntax_cyan: 0x94e2d5,
    syntax_number: 0xfab387,
    terminal_bg: 0x1e1e2e,
    terminal_fg: 0xcdd6f4,
    terminal_selection: 0x45475a,
    find_match: 0x5b4f3c,
    terminal_find_current: 0x9a6a2c,
    editor_find_selection: 0x89b4fa40,
    ansi: [
        0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8, //
        0x585b70, 0xf37799, 0x89d88b, 0xebd391, 0x74a8fc, 0xf2aede, 0x6bd7ca, 0xbac2de,
    ],
};

/// Catppuccin's light theme, with its green, yellow, orange, blue and teal
/// darkened, and its terminal's whites: as published they're too faint to
/// read as text, which is most of what Heatblast draws in them.
const CATPPUCCIN_LATTE: Palette = Palette {
    app_bg: 0xeff1f5,
    sidebar_bg: 0xe6e9ef,
    panel_bg: 0xf7f8fa,
    border: 0xccd0da,
    hover: 0xdce0e8,
    selected: 0xccd0da,
    text: 0x4c4f69,
    muted: 0x5c5f77,
    faint: 0x8489a0,
    accent: 0x1a5be0,
    green: 0x2c7a1c,
    yellow: 0x925800,
    red: 0xd20f39,
    flame: 0xb04400,
    added_bg: 0x40a02b24,
    removed_bg: 0xd20f391a,
    added_word_bg: 0x40a02b52,
    removed_word_bg: 0xd20f3940,
    hunk_bg: 0x1e66f514,
    overlay: 0x00000059,
    syntax_keyword: 0x8839ef,
    syntax_comment: 0x6a6d83,
    syntax_cyan: 0x0f7278,
    syntax_number: 0xb04400,
    terminal_bg: 0xeff1f5,
    terminal_fg: 0x4c4f69,
    terminal_selection: 0xc6d3ee,
    find_match: 0xf0dca8,
    terminal_find_current: 0xe8b04a,
    editor_find_selection: 0x1a5be038,
    ansi: [
        0x4c4f69, 0xd20f39, 0x2c7a1c, 0x925800, 0x1a5be0, 0xb8379a, 0x0f7278, 0x6a6d83, //
        0x5c5f77, 0xb50d31, 0x246617, 0x7c4a00, 0x154bbd, 0x9c2d82, 0x0b5f64, 0x8489a0,
    ],
};

type Appearance = (Theme, MonoFont);

thread_local! {
    /// What's on. For this thread, which is the one that draws: a background
    /// task has no use for it, and tests that run side by side each get
    /// their own.
    static CURRENT: Cell<Appearance> = const {
        Cell::new((Theme::HeatblastDark, MonoFont::JetbrainsMono))
    };
}

/// WCAG's contrast of two opaque colours, from 1 to 21.
pub fn contrast(a: u32, b: u32) -> f32 {
    let luminance = |color: u32| {
        let channel = |shift: u32| {
            let v = ((color >> shift) & 0xff) as f32 / 255.;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Everything drawn from now on is in these. What's on screen, and what
/// keeps colours of its own, is the caller's to update.
pub fn set(theme: Theme, font: MonoFont) {
    CURRENT.set((theme, font));
}

pub fn current() -> Theme {
    CURRENT.get().0
}

/// The font code is shown in: terminals, the editor and diffs.
pub fn mono_font() -> &'static str {
    CURRENT.get().1.family()
}

pub fn palette() -> &'static Palette {
    current().palette()
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn hexa(value: u32) -> Hsla {
    rgba(value).into()
}

pub fn app_bg() -> Hsla {
    hex(palette().app_bg)
}
pub fn sidebar_bg() -> Hsla {
    hex(palette().sidebar_bg)
}
pub fn panel_bg() -> Hsla {
    hex(palette().panel_bg)
}
pub fn border() -> Hsla {
    hex(palette().border)
}
pub fn hover() -> Hsla {
    hex(palette().hover)
}
pub fn selected() -> Hsla {
    hex(palette().selected)
}
pub fn text() -> Hsla {
    hex(palette().text)
}
pub fn muted() -> Hsla {
    hex(palette().muted)
}
pub fn faint() -> Hsla {
    hex(palette().faint)
}
pub fn accent() -> Hsla {
    hex(palette().accent)
}
pub fn green() -> Hsla {
    hex(palette().green)
}
pub fn yellow() -> Hsla {
    hex(palette().yellow)
}
pub fn red() -> Hsla {
    hex(palette().red)
}
pub fn flame() -> Hsla {
    hex(palette().flame)
}
/// Behind an owner's initials: one of a few quiet colours, always the same
/// for the same name.
pub fn initials_bg(name: &str) -> Hsla {
    const COLOURS: [u32; 8] = [
        0x3f6796, 0x7a4f8f, 0x3f7a62, 0x96603a, 0x8c4a5a, 0x3b7a86, 0x5b5a9e, 0x6f7238,
    ];
    let hash = crate::text::fnv1a(crate::text::FNV_START, name.as_bytes());
    // Its high half: the low bits alone follow the last letter.
    hex(COLOURS[(hash >> 32) as usize % COLOURS.len()])
}
/// The initials on it, the same in every theme as the colours under them are.
pub fn initials_text() -> Hsla {
    hex(0xe6e8ec)
}
pub fn added_bg() -> Hsla {
    hexa(palette().added_bg)
}
pub fn removed_bg() -> Hsla {
    hexa(palette().removed_bg)
}
/// Behind the words that changed within a changed line.
pub fn added_word_bg() -> Hsla {
    hexa(palette().added_word_bg)
}
pub fn removed_word_bg() -> Hsla {
    hexa(palette().removed_word_bg)
}
pub fn syntax_keyword() -> Hsla {
    hex(palette().syntax_keyword)
}
pub fn syntax_comment() -> Hsla {
    hex(palette().syntax_comment)
}
pub fn syntax_cyan() -> Hsla {
    hex(palette().syntax_cyan)
}
pub fn syntax_number() -> Hsla {
    hex(palette().syntax_number)
}
pub fn hunk_bg() -> Hsla {
    hexa(palette().hunk_bg)
}
pub fn overlay() -> Hsla {
    hexa(palette().overlay)
}
pub fn terminal_bg() -> Hsla {
    hex(palette().terminal_bg)
}
pub fn terminal_selection() -> Hsla {
    hex(palette().terminal_selection)
}
/// A match of a find, in a terminal, a file or many, and the one the
/// terminal's is on.
pub fn find_match() -> Hsla {
    hex(palette().find_match)
}
/// The match a file's find is on, and its text: in the colour that stands
/// out most, with text as on a filled button, as syntax colours can't be
/// read on it.
pub fn editor_find_current() -> Hsla {
    yellow()
}
pub fn editor_find_current_text() -> Hsla {
    app_bg()
}
/// The selection while a file's find is open: over the matches, so it lets
/// them through. On plain text it looks as [`terminal_selection`] does.
pub fn editor_find_selection() -> Hsla {
    hexa(palette().editor_find_selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every theme's text can be read where it's drawn. A palette made for
    /// swatches, as Catppuccin's light one is, has yellows that can't.
    #[test]
    fn every_themes_text_is_readable() {
        for theme in Theme::ALL {
            let p = theme.palette();
            let check = |what: &str, color: u32, on: u32, least: f32| {
                let got = contrast(color, on);
                let name = theme.name();
                assert!(got >= least, "{name}: {what} is {got:.1}, not {least}");
            };
            for (on, bg) in [("app", p.app_bg), ("sidebar", p.sidebar_bg)] {
                check(&format!("text on {on}"), p.text, bg, 6.);
                check(&format!("muted on {on}"), p.muted, bg, 4.5);
                check(&format!("faint on {on}"), p.faint, bg, 2.6);
                for (what, color) in [
                    ("accent", p.accent),
                    ("green", p.green),
                    ("yellow", p.yellow),
                    ("red", p.red),
                    ("flame", p.flame),
                ] {
                    check(&format!("{what} on {on}"), color, bg, 4.2);
                }
            }
            for (what, color) in [
                ("keyword", p.syntax_keyword),
                ("comment", p.syntax_comment),
                ("cyan", p.syntax_cyan),
                ("number", p.syntax_number),
            ] {
                check(what, color, p.app_bg, 4.2);
            }
            check("terminal text", p.terminal_fg, p.terminal_bg, 6.);
            check("a terminal match", p.terminal_fg, p.find_match, 3.);
            for (ix, color) in p.ansi.into_iter().enumerate() {
                // Black, and its bright one, are for backgrounds in the dark.
                if theme.is_light() || ix % 8 != 0 {
                    check(&format!("colour {ix}"), color, p.terminal_bg, 3.);
                }
            }
        }
    }

    #[test]
    fn themes_are_as_dark_or_light_as_they_say() {
        let light = Theme::ALL.iter().filter(|theme| theme.is_light());
        assert_eq!(light.count(), 2);
        for theme in Theme::ALL {
            let p = theme.palette();
            let text_is_darker = contrast(p.text, 0) < contrast(p.app_bg, 0);
            assert_eq!(theme.is_light(), text_is_darker, "{}", theme.name());
        }
    }

    /// The bundled fonts load under the names used for them, and the icon
    /// one has icons. A name that's off by a little isn't an error to GPUI,
    /// which draws boxes with a question mark instead.
    #[test]
    #[cfg(target_os = "macos")]
    fn the_bundled_fonts_load_by_name() {
        use gpui::{PlatformTextSystem as _, font};
        let fonts = gpui_platform_apple::AppleTextSystem::new();
        fonts.add_fonts(bundled_fonts()).unwrap();
        let names = fonts.all_font_names();
        for family in [MonoFont::JetbrainsMono.family(), TERMINAL_ICON_FONT] {
            let ours: Vec<_> = names
                .iter()
                .filter(|name| name.contains("JetBrains"))
                .collect();
            assert!(
                names.iter().any(|name| name == family),
                "no {family} in {ours:?}"
            );
            fonts.font_id(&font(family)).unwrap();
        }
        let id = fonts.font_id(&font(TERMINAL_ICON_FONT)).unwrap();
        for icon in ['\u{e0a0}', '\u{f07b}', '\u{e7a8}', '\u{f0219}'] {
            assert!(fonts.glyph_for_char(id, icon).is_some(), "no {icon:?}");
        }
    }
}
