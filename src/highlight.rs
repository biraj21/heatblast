//! Syntax colours for the diff view and the editor, from tree-sitter and each
//! grammar's own highlight query. Whole files are highlighted, never the diff's fragments,
//! so a line inside a multi-line string or comment is coloured as what it
//! is. The result is kept per line, with a hash of each line's text, so the
//! diff only uses colours for lines that really match.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::OnceLock;

use gpui::{FontStyle, FontWeight, HighlightStyle};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

use crate::text;
use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
    Json,
    Toml,
    Yaml,
    Markdown,
    MarkdownInline,
    Shell,
    Css,
    Astro,
}

const LANGUAGES: usize = 14;

/// File extensions, and the names code fences and injections use.
const NAMES_BY_LANGUAGE: &[(&str, Language)] = &[
    ("rs", Language::Rust),
    ("rust", Language::Rust),
    ("ts", Language::TypeScript),
    ("mts", Language::TypeScript),
    ("cts", Language::TypeScript),
    ("typescript", Language::TypeScript),
    ("tsx", Language::Tsx),
    ("js", Language::JavaScript),
    ("jsx", Language::JavaScript),
    ("mjs", Language::JavaScript),
    ("cjs", Language::JavaScript),
    ("javascript", Language::JavaScript),
    ("py", Language::Python),
    ("pyi", Language::Python),
    ("python", Language::Python),
    ("go", Language::Go),
    ("golang", Language::Go),
    ("json", Language::Json),
    ("jsonc", Language::Json),
    ("toml", Language::Toml),
    ("yaml", Language::Yaml),
    ("yml", Language::Yaml),
    ("md", Language::Markdown),
    ("markdown", Language::Markdown),
    ("markdown_inline", Language::MarkdownInline),
    ("sh", Language::Shell),
    ("bash", Language::Shell),
    ("zsh", Language::Shell),
    ("shell", Language::Shell),
    ("console", Language::Shell),
    ("css", Language::Css),
    ("astro", Language::Astro),
];

/// Astro's markup, coloured as TSX's is: tags and attributes, with
/// components told from elements by their capital. The grammar's own query
/// colours brackets and gives attributes and doctypes other names.
const ASTRO_HIGHLIGHTS: &str = r#"
((tag_name) @tag (#match? @tag "^[^A-Z]"))
((tag_name) @constructor (#match? @constructor "^[A-Z]"))
(erroneous_end_tag_name) @tag
(doctype) @tag
(attribute_name) @attribute
(attribute "=" @operator)
(attribute (attribute_value) @string)
(quoted_attribute_value) @string
(attribute_backtick_string) @string
(comment) @comment
"#;

/// The code inside Astro's markup, each piece by itself. Markup splits an
/// expression in pieces, `{items.map((item) => (` and `))}`, and the
/// grammar's own query joins all of a file's into one text. That runs
/// neighbours together, so `{a}{await b}` has no `await`, and one slip spoils
/// the rest. A piece alone still has its strings, keywords and names.
///
/// An attribute's expression isn't split, and can have markup in it: TSX.
///
/// After a mistake in the markup, the grammar can call the rest of the file a
/// `frontmatter_js_block`. A real one comes after `---`, and is in an `ERROR`,
/// not a `frontmatter`, for some of the time it's being typed.
const ASTRO_INJECTIONS: &str = r#"
([
  (frontmatter (frontmatter_js_block) @injection.content)
  (frontmatter (ERROR (frontmatter_js_block) @injection.content))
  (ERROR "---" (frontmatter_js_block) @injection.content)
  (permissible_text) @injection.content
  (script_element (raw_text) @injection.content)
] (#set! injection.language "typescript"))
((attribute_js_expr) @injection.content
  (#set! injection.language "tsx"))
(style_element (raw_text) @injection.content
  (#set! injection.language "css"))
"#;

impl Language {
    /// By file name, as editors do.
    pub fn for_path(path: impl AsRef<std::path::Path>) -> Option<Self> {
        let name = path.as_ref().file_name()?.to_string_lossy();
        let name = name.as_ref();
        match name {
            "Cargo.lock" | "Pipfile" | "poetry.lock" | "uv.lock" => return Some(Language::Toml),
            ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile" | ".envrc" => {
                return Some(Language::Shell);
            }
            _ => {}
        }
        // `.env`, `.env.local`, `prod.env`: `KEY=value` lines and `#`
        // comments, which read as shell.
        if name == ".env" || name.starts_with(".env.") || name.ends_with(".env") {
            return Some(Language::Shell);
        }
        let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
        Self::for_name(&extension)
    }

    /// By the names code fences and injections use: `rust`, `ts`, `sh`.
    fn for_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        NAMES_BY_LANGUAGE
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, language)| *language)
    }

    /// Every name and file extension the language goes by.
    pub fn aliases(self) -> impl Iterator<Item = &'static str> {
        NAMES_BY_LANGUAGE
            .iter()
            .filter(move |(_, language)| *language == self)
            .map(|(name, _)| *name)
    }

    /// Every language, for registering them all with the editor.
    pub const ALL: [Language; LANGUAGES] = [
        Language::Rust,
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Python,
        Language::Go,
        Language::Json,
        Language::Toml,
        Language::Yaml,
        Language::Markdown,
        Language::MarkdownInline,
        Language::Shell,
        Language::Css,
        Language::Astro,
    ];

    /// The name the editor knows the language by. Injections, such as a
    /// fenced code block in Markdown, name languages the same way.
    pub fn name(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::TypeScript => "typescript",
            Language::Tsx => "tsx",
            Language::JavaScript => "javascript",
            Language::Python => "python",
            Language::Go => "go",
            Language::Json => "json",
            Language::Toml => "toml",
            Language::Yaml => "yaml",
            Language::Markdown => "markdown",
            Language::MarkdownInline => "markdown_inline",
            Language::Shell => "bash",
            Language::Css => "css",
            Language::Astro => "astro",
        }
    }

    /// The grammar, its highlight query and its injection query.
    pub fn grammar(self) -> (tree_sitter::Language, String, &'static str) {
        let typescript_highlights = || {
            // TypeScript's query adds to JavaScript's.
            format!(
                "{}\n{}",
                tree_sitter_typescript::HIGHLIGHTS_QUERY,
                tree_sitter_javascript::HIGHLIGHT_QUERY
            )
        };
        match self {
            Language::Rust => (
                tree_sitter_rust::LANGUAGE.into(),
                tree_sitter_rust::HIGHLIGHTS_QUERY.into(),
                tree_sitter_rust::INJECTIONS_QUERY,
            ),
            Language::TypeScript => (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                typescript_highlights(),
                tree_sitter_javascript::INJECTIONS_QUERY,
            ),
            Language::Tsx => (
                tree_sitter_typescript::LANGUAGE_TSX.into(),
                format!(
                    "{}\n{}",
                    typescript_highlights(),
                    tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
                ),
                tree_sitter_javascript::INJECTIONS_QUERY,
            ),
            Language::JavaScript => (
                tree_sitter_javascript::LANGUAGE.into(),
                format!(
                    "{}\n{}",
                    tree_sitter_javascript::HIGHLIGHT_QUERY,
                    tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
                ),
                tree_sitter_javascript::INJECTIONS_QUERY,
            ),
            Language::Python => (
                tree_sitter_python::LANGUAGE.into(),
                tree_sitter_python::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Go => (
                tree_sitter_go::LANGUAGE.into(),
                tree_sitter_go::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Json => (
                tree_sitter_json::LANGUAGE.into(),
                tree_sitter_json::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Toml => (
                tree_sitter_toml_ng::LANGUAGE.into(),
                tree_sitter_toml_ng::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Yaml => (
                tree_sitter_yaml::LANGUAGE.into(),
                tree_sitter_yaml::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Markdown => (
                tree_sitter_md::LANGUAGE.into(),
                tree_sitter_md::HIGHLIGHT_QUERY_BLOCK.into(),
                tree_sitter_md::INJECTION_QUERY_BLOCK,
            ),
            Language::MarkdownInline => (
                tree_sitter_md::INLINE_LANGUAGE.into(),
                tree_sitter_md::HIGHLIGHT_QUERY_INLINE.into(),
                tree_sitter_md::INJECTION_QUERY_INLINE,
            ),
            Language::Shell => (
                tree_sitter_bash::LANGUAGE.into(),
                tree_sitter_bash::HIGHLIGHT_QUERY.into(),
                "",
            ),
            Language::Css => (
                tree_sitter_css::LANGUAGE.into(),
                tree_sitter_css::HIGHLIGHTS_QUERY.into(),
                "",
            ),
            Language::Astro => (
                tree_sitter_astro::LANGUAGE.into(),
                ASTRO_HIGHLIGHTS.into(),
                ASTRO_INJECTIONS,
            ),
        }
    }

    /// The grammar and its queries, compiled once, on first use.
    fn config(self) -> Option<&'static HighlightConfiguration> {
        static CONFIGS: [OnceLock<Option<HighlightConfiguration>>; LANGUAGES] =
            [const { OnceLock::new() }; LANGUAGES];
        CONFIGS[self as usize]
            .get_or_init(|| {
                let (language, highlights, injections) = self.grammar();
                let mut config = HighlightConfiguration::new(
                    language,
                    format!("{self:?}"),
                    &highlights,
                    injections,
                    "",
                )
                .map_err(|error| log::warn!("{self:?} highlighting is off: {error}"))
                .ok()?;
                config.configure(&CAPTURES.map(|capture| capture.name));
                Some(config)
            })
            .as_ref()
    }
}

/// A kind of code that's coloured.
pub struct Capture {
    /// The name the grammars' queries give it. A longer name such as
    /// `function.method` takes the colour of `function`.
    pub name: &'static str,
    /// The name gpui-component's editor knows it by. The editor matches
    /// captures against its own fixed list, so one it doesn't know is
    /// renamed in the query it's given.
    pub editor: &'static str,
    pub look: Look,
}

/// How a kind of code is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Comment,
    Keyword,
    String,
    /// Escapes, symbols, regular expressions, operators, links.
    Special,
    Function,
    Type,
    Number,
    /// Attributes, properties, tags, labels, built-in variables.
    Name,
    Title,
    Emphasis,
    Strong,
}

impl Look {
    pub fn style(self) -> HighlightStyle {
        let color = |c| HighlightStyle {
            color: Some(c),
            ..Default::default()
        };
        match self {
            Look::Comment => HighlightStyle {
                color: Some(theme::syntax_comment()),
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            },
            Look::Keyword => color(theme::syntax_keyword()),
            Look::String => color(theme::green()),
            Look::Special => color(theme::syntax_cyan()),
            Look::Function => color(theme::accent()),
            Look::Type => color(theme::yellow()),
            Look::Number => color(theme::syntax_number()),
            Look::Name => color(theme::red()),
            Look::Title => HighlightStyle {
                color: Some(theme::accent()),
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
            Look::Emphasis => HighlightStyle {
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            },
            Look::Strong => HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
        }
    }
}

const fn capture(name: &'static str, editor: &'static str, look: Look) -> Capture {
    Capture { name, editor, look }
}

/// Every kind of code that's coloured, for the review and the editor alike,
/// so code looks the same in both.
pub const CAPTURES: [Capture; 26] = [
    capture("attribute", "attribute", Look::Name),
    capture("comment", "comment", Look::Comment),
    capture("comment.doc", "comment.doc", Look::Comment),
    capture("constant", "constant", Look::Number),
    capture("boolean", "boolean", Look::Number),
    capture("number", "number", Look::Number),
    capture("constructor", "constructor", Look::Type),
    capture("type", "type", Look::Type),
    capture("escape", "string.escape", Look::Special),
    capture("string.special", "string.special", Look::Special),
    capture(
        "string.special.symbol",
        "string.special.symbol",
        Look::Special,
    ),
    capture("string.regex", "string.regex", Look::Special),
    capture("string", "string", Look::String),
    capture("function", "function", Look::Function),
    capture("keyword", "keyword", Look::Keyword),
    capture("operator", "operator", Look::Special),
    capture("label", "label", Look::Name),
    capture("property", "property", Look::Name),
    capture("tag", "tag", Look::Name),
    capture("variable.builtin", "variable.special", Look::Name),
    capture("text.title", "title", Look::Title),
    capture("text.literal", "text.literal", Look::String),
    capture("text.uri", "link_uri", Look::Special),
    capture("text.reference", "link_text", Look::Function),
    capture("text.emphasis", "emphasis", Look::Emphasis),
    capture("text.strong", "emphasis.strong", Look::Strong),
];

#[cfg(test)]
pub fn name(ix: u8) -> &'static str {
    CAPTURES[ix as usize].name
}

/// How a capture from [`CAPTURES`] is drawn.
pub fn style(ix: u8) -> HighlightStyle {
    CAPTURES
        .get(ix as usize)
        .map_or_else(HighlightStyle::default, |capture| capture.look.style())
}

/// Coloured pieces of one line: byte ranges within it, and what they are./// Coloured pieces of one line: byte ranges within it, and what they are.
pub type Spans = Vec<(Range<u32>, u8)>;

/// A whole file's colours, line by line.
pub struct FileColors {
    lines: Vec<Spans>,
    hashes: Vec<u64>,
}

impl FileColors {
    /// The colours of line `number` (from 1), if `text` is what that line
    /// held when it was highlighted. A Windows line ending doesn't count:
    /// Git shows a line without one when `core.autocrlf` converts it.
    pub fn line(&self, number: u32, text: &str) -> Option<&Spans> {
        let ix = number.checked_sub(1)? as usize;
        (self.hashes.get(ix) == Some(&hash(text))).then(|| &self.lines[ix])
    }
}

fn hash(line: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text::without_cr(line).hash(&mut hasher);
    hasher.finish()
}

/// Highlights a whole file. `None` for a language that couldn't be set up
/// or text the parser gave up on.
pub fn highlight(language: Language, text: &str) -> Option<FileColors> {
    let config = language.config()?;
    let mut highlighter = Highlighter::new();
    let events = highlighter
        .highlight(config, text.as_bytes(), None, None, |name| {
            Language::for_name(name).and_then(Language::config)
        })
        .ok()?;

    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(ix, _)| ix + 1))
        .collect();
    // Where line `ix` ends: before its `\n`, and before a `\r` ahead of it.
    let line_end = |ix: usize| -> usize {
        let end = starts
            .get(ix + 1)
            .map(|next| next - 1)
            .unwrap_or(text.len());
        if text[starts[ix]..end].ends_with('\r') {
            end - 1
        } else {
            end
        }
    };
    let mut lines: Vec<Spans> = vec![Vec::new(); starts.len()];
    let mut stack: Vec<u8> = Vec::new();
    for event in events {
        match event.ok()? {
            HighlightEvent::HighlightStart(h) => stack.push(h.0 as u8),
            HighlightEvent::HighlightEnd => {
                stack.pop();
            }
            HighlightEvent::Source { start, end } => {
                let Some(&style) = stack.last() else {
                    continue;
                };
                // Split the piece at line ends.
                let mut line = starts.partition_point(|&s| s <= start) - 1;
                let mut from = start;
                while from < end {
                    let line_start = starts[line];
                    let to = end.min(line_end(line));
                    if to > from {
                        lines[line]
                            .push(((from - line_start) as u32..(to - line_start) as u32, style));
                    }
                    from = starts.get(line + 1).copied().unwrap_or(text.len());
                    line += 1;
                    if line >= starts.len() {
                        break;
                    }
                }
            }
        }
    }
    let hashes = starts
        .iter()
        .enumerate()
        .map(|(ix, &start)| hash(&text[start..line_end(ix)]))
        .collect();
    Some(FileColors { lines, hashes })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn names(colors: &FileColors, number: u32, text: &str) -> Vec<(String, &'static str)> {
        colors
            .line(number, text)
            .unwrap()
            .iter()
            .map(|(range, ix)| {
                (
                    text[range.start as usize..range.end as usize].to_string(),
                    CAPTURES[*ix as usize].name,
                )
            })
            .collect()
    }

    #[test]
    fn every_language_compiles_its_queries() {
        for language in [
            Language::Rust,
            Language::TypeScript,
            Language::Tsx,
            Language::JavaScript,
            Language::Python,
            Language::Go,
            Language::Json,
            Language::Toml,
            Language::Yaml,
            Language::Markdown,
            Language::MarkdownInline,
            Language::Shell,
            Language::Css,
            Language::Astro,
        ] {
            assert!(language.config().is_some(), "{language:?}");
        }
    }

    #[test]
    fn whole_files_colour_lines_inside_comments_and_strings() {
        let text = "fn main() {\n    /* a comment\n    still a comment */\n    let s = \"one\n two\";\n}\n";
        let colors = highlight(Language::Rust, text).unwrap();
        assert!(names(&colors, 1, "fn main() {").contains(&("fn".into(), "keyword")));
        // Alone, this line would look like code.
        assert_eq!(
            names(&colors, 3, "    still a comment */"),
            [("    still a comment */".into(), "comment")]
        );
        assert_eq!(names(&colors, 5, " two\";"), [(" two\"".into(), "string")]);
        // A line that doesn't match what was highlighted gets nothing.
        assert!(colors.line(3, "something else").is_none());
        assert!(colors.line(99, "").is_none());
    }

    #[test]
    fn languages_come_from_file_names() {
        assert_eq!(Language::for_path("src/main.rs"), Some(Language::Rust));
        assert_eq!(Language::for_path("web/App.TSX"), Some(Language::Tsx));
        assert_eq!(Language::for_path("Cargo.lock"), Some(Language::Toml));
        assert_eq!(Language::for_path("ci/deploy.yml"), Some(Language::Yaml));
        assert_eq!(
            Language::for_path("src/pages/index.astro"),
            Some(Language::Astro)
        );
        assert_eq!(Language::for_path("Makefile"), None);
        assert_eq!(Language::for_path("notes.txt"), None);
    }

    #[test]
    fn code_in_markdown_is_coloured_as_its_language() {
        let text = "# Title\n\n```rust\nlet x = 1;\n```\n";
        let colors = highlight(Language::Markdown, text).unwrap();
        assert!(names(&colors, 1, "# Title").contains(&("Title".into(), "text.title")));
        assert!(names(&colors, 4, "let x = 1;").contains(&("let".into(), "keyword")));
    }

    #[test]
    fn astro_colours_its_markup_and_the_code_in_it() {
        let colors = highlight(Language::Astro, ASTRO).unwrap();
        let has = |line: &str, piece: &str, name: &str| {
            let number = ASTRO.lines().position(|l| l == line).unwrap() as u32 + 1;
            let names = names(&colors, number, line);
            assert!(
                names.contains(&(piece.into(), name)),
                "{piece:?} isn't {name} in {names:?}"
            );
        };
        has("import Card from \"./Card.astro\";", "import", "keyword");
        has("<!-- a note -->", "<!-- a note -->", "comment");
        let card = "<Card title={`Hi ${items.length}`} open class=\"wide\">";
        has(card, "Card", "constructor");
        has(card, "title", "attribute");
        has(card, "length", "property");
        has(card, "\"wide\"", "string");
        has("  {/* a comment */}", "/* a comment */", "comment");
        // Neighbours aren't run together.
        has("  {items.length}{await load(1)}", "length", "property");
        has("  {items.length}{await load(1)}", "await", "keyword");
        // Code and markup inside each other, however deep.
        has("  {items.map((item) => (", "=>", "operator");
        let item = "    <li class=\"q\">Don't {item.name ?? \"none\"}</li>";
        has(item, "li", "tag");
        has(item, "\"none\"", "string");
        has("  {items.length > 0 && <br>}", "0", "number");
        has("  {items.length > 0 && <br>}", "br", "tag");
        has("  const n: number = 1;", "const", "keyword");
        has("  .q { color: red; }", "color", "property");

        // Markup in an attribute's expression, and types.
        let line = "<List row={(x: Item) => <b>{pick<Item>(x)}</b>} />";
        let colors = highlight(Language::Astro, line).unwrap();
        let names = names(&colors, 1, line);
        for (piece, name) in [("b", "tag"), ("pick", "function"), ("Item", "type")] {
            assert!(
                names.contains(&(piece.into(), name)),
                "{piece} in {names:?}"
            );
        }
    }

    #[test]
    fn astro_with_a_mistake_keeps_the_colours_it_can() {
        // A tag and an expression left open, as while typing.
        let text = "---\nconst a = 1;\n---\n<div class=\"x\n<p>{a</p>\n<style>\n.q { color: red; }\n</style>\n";
        let colors = highlight(Language::Astro, text).unwrap();
        assert!(names(&colors, 2, "const a = 1;").contains(&("const".into(), "keyword")));
        // The closing `---` isn't typed yet.
        let text = "---\nconst a = 1;\n";
        let colors = highlight(Language::Astro, text).unwrap();
        assert!(names(&colors, 2, "const a = 1;").contains(&("const".into(), "keyword")));
        // Markup after a mistake isn't taken for frontmatter.
        for mistake in ["<!-- a", "</b>", "}"] {
            let text = format!("---\nconst a = 1;\n---\n{mistake}\n<p>const b</p>\n");
            let colors = highlight(Language::Astro, &text).unwrap();
            assert!(names(&colors, 2, "const a = 1;").contains(&("const".into(), "keyword")));
            assert_eq!(names(&colors, 5, "<p>const b</p>"), [], "{mistake}");
        }
        // Cut off at every so many characters.
        for cut in (0..ASTRO.len()).step_by(3) {
            assert!(highlight(Language::Astro, &ASTRO[..cut]).is_some(), "{cut}");
        }
    }

    #[test]
    fn astro_nested_very_deep_doesnt_crash() {
        // Unlimited, the grammar's scanner overflowed at 10,000 on as little
        // stack as macOS gives a background thread. See its README.
        let parse = || {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_astro::LANGUAGE.into())
                .unwrap();
            for start in ["---\n", "<p a={", "<p a=`", "{"] {
                let text = start.to_string() + &"`${".repeat(100_000);
                assert!(parser.parse(&text, None).is_some(), "{start}");
            }
        };
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(parse)
            .unwrap()
            .join()
            .unwrap();

        // Past the limit there are still colours.
        let text = format!("<p a={{{}", "`${".repeat(500));
        let colors = highlight(Language::Astro, &text).unwrap();
        assert!(names(&colors, 1, &text).contains(&("p".into(), "tag")));
        // Side by side, any number are fine.
        let text = format!("<p a={{{}1}} />", "`${b}` + ".repeat(2_000));
        let colors = highlight(Language::Astro, &text).unwrap();
        assert!(names(&colors, 1, &text).contains(&("1".into(), "number")));
    }

    pub const ASTRO: &str = r#"---
import Card from "./Card.astro";
const { items } = Astro.props;
---
<!-- a note -->
<Card title={`Hi ${items.length}`} open class="wide">
  {/* a comment */}
  {items.length}{await load(1)}
  {items.map((item) => (
    <li class="q">Don't {item.name ?? "none"}</li>
  ))}
  {items.length > 0 && <br>}
</Card>
<script>
  const n: number = 1;
</script>
<style>
  .q { color: red; }
</style>
"#;
}
