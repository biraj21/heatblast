//! What Heatblast takes a text file to be, decided once for the editor, the
//! review and syntax colours: which files are binary, what a line is, and
//! how big a file is still read for colouring or a diff.

/// A file with a NUL byte in its first this-many bytes is binary: Git's own
/// test, so Heatblast and Git agree on which files have a text diff.
pub const SNIFF_BYTES: usize = 8000;

/// Whether `bytes`, the start of a file or all of it, look binary.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0)
}

/// The biggest file the review reads from disk, as a new file to show or a
/// whole file to colour. Bigger ones are generated or data, and reading
/// them on every refresh would cost more than they're worth.
pub const MAX_READ_BYTES: u64 = 1024 * 1024;

/// The lines of `text` as Git counts them: split at `\n`, with a final
/// newline ending the last line rather than starting another. A `\r` before
/// the `\n` stays on its line, as it does in Git's diff of the file.
pub fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split_terminator('\n')
}

/// A line without the `\r` of a Windows line ending: what's the same between
/// a line read from disk and that line from Git with `core.autocrlf`, which
/// shows it without one.
pub fn without_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Input methods count text in UTF-16 units; Rust counts bytes. These turn
/// one into the other for the terminal and the text fields alike. An offset
/// inside a character moves back to its start, and one past the end is the
/// end, so a slice made from either is always valid.
pub fn utf16_to_byte(text: &str, utf16: usize) -> usize {
    let mut count = 0;
    for (byte, c) in text.char_indices() {
        if count + c.len_utf16() > utf16 {
            return byte;
        }
        count += c.len_utf16();
    }
    text.len()
}

/// See [`utf16_to_byte`].
pub fn byte_to_utf16(text: &str, byte: usize) -> usize {
    text[..text.floor_char_boundary(byte)]
        .encode_utf16()
        .count()
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The part of `text` between two UTF-16 offsets.
pub fn utf16_slice(text: &str, range: std::ops::Range<usize>) -> &str {
    let start = utf16_to_byte(text, range.start);
    let end = utf16_to_byte(text, range.end).max(start);
    &text[start..end]
}

/// `range` limited to `text`, with both ends moved onto character starts.
pub fn clamp_utf16(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let start = byte_to_utf16(text, utf16_to_byte(text, range.start));
    let end = byte_to_utf16(text, utf16_to_byte(text, range.end)).max(start);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_ranges_respect_characters() {
        let text = "a🙂b";
        assert_eq!(utf16_len(text), 4);
        assert_eq!(utf16_slice(text, 1..3), "🙂");
        // Half a surrogate pair moves to the character's start.
        assert_eq!(utf16_slice(text, 2..4), "🙂b");
        assert_eq!(clamp_utf16(text, 2..9), 1..4);
        assert_eq!(utf16_slice(text, 9..12), "");
        assert_eq!(utf16_to_byte(text, 2), 1);
        assert_eq!(byte_to_utf16(text, 3), 1, "inside the emoji");
        assert_eq!(byte_to_utf16(text, 99), 4);
    }

    #[test]
    fn lines_are_what_git_counts() {
        fn split(text: &str) -> Vec<&str> {
            lines(text).collect()
        }
        assert_eq!(split("a\nb\n"), ["a", "b"]);
        assert_eq!(split("a\nb"), ["a", "b"]);
        assert_eq!(split("a\r\nb\r\n"), ["a\r", "b\r"]);
        assert_eq!(split("\n"), [""]);
        assert!(split("").is_empty());
        assert_eq!(without_cr("a\r"), "a");
        assert_eq!(without_cr("a\r\r"), "a\r");
        assert!(looks_binary(b"\x89PNG\0"));
        assert!(!looks_binary(&[b'a'; SNIFF_BYTES * 2]));
        let mut late = vec![b'a'; SNIFF_BYTES];
        late.push(0);
        assert!(
            !looks_binary(&late),
            "only the start is looked at, as Git does"
        );
    }
}
