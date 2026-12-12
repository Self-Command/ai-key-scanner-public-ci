//! Byte-offset to line-number index for one scanned text.
//!
//! 0.3.0 computed a line number with `text.count("\n", 0, index) + 1` and the
//! line text with a pair of `str.rfind`/`str.find` calls *per match*, which is
//! quadratic on dense files. The design (O4) replaces that with one pass over
//! the text: every line start is recorded once, then a binary search answers
//! both questions. Offsets are UTF-8 byte offsets, exactly like
//! [`akc_rules::RuleMatch::start`], so multi-byte characters (Chinese text,
//! emoji) cannot shift the result.

/// One-pass line-start index over a scanned text.
///
/// The index stores the byte offset of the first character of every line.
/// Text ending in `\n` therefore has an extra empty last line, which is what
/// `0.3.0`'s `count("\n") + 1` arithmetic also produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset of every line start; always begins with `0`.
    starts: Vec<usize>,
}

impl LineIndex {
    /// Index `text` by scanning it once for `\n` bytes.
    pub fn new(text: &str) -> Self {
        let mut starts = Vec::with_capacity(text.len() / 32 + 1);
        starts.push(0);
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_offset, byte)| *byte == b'\n')
                .map(|(offset, _byte)| offset + 1),
        );
        Self { starts }
    }

    /// Number of lines in the indexed text (at least one).
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    /// 1-based line number containing byte offset `offset`.
    ///
    /// Matches `0.3.0`'s `text.count("\n", 0, index) + 1`: only newlines
    /// strictly before `offset` are counted. An offset at or past the end of the
    /// text maps to the last line.
    pub fn line_number(&self, offset: usize) -> u64 {
        let line = self.starts.partition_point(|start| *start <= offset);
        line.max(1) as u64
    }

    /// Byte range of the line containing `offset`, without the trailing `\n`.
    ///
    /// The range still contains a `\r` on CRLF input, which
    /// [`LineIndex::line_text`] trims exactly like Python's `str.strip()`.
    pub fn line_bounds(&self, text_len: usize, offset: usize) -> (usize, usize) {
        let line = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.starts.get(line).copied().unwrap_or(0);
        let end = match self.starts.get(line + 1) {
            Some(next) => next.saturating_sub(1),
            None => text_len,
        };
        (start.min(text_len), end.min(text_len))
    }

    /// The line containing `offset`, trimmed of surrounding whitespace.
    ///
    /// This is `0.3.0`'s `util.line_at`: `text[start:end].strip()`.
    pub fn line_text<'a>(&self, text: &'a str, offset: usize) -> &'a str {
        let (start, end) = self.line_bounds(text.len(), offset);
        text.get(start..end).unwrap_or("").trim()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lines_like_python() {
        let text = "one\ntwo\nthree";
        let index = LineIndex::new(text);
        assert_eq!(index.line_count(), 3);
        assert_eq!(index.line_number(0), 1);
        assert_eq!(index.line_number(3), 1, "the newline belongs to line 1");
        assert_eq!(index.line_number(4), 2);
        assert_eq!(index.line_number(7), 2, "the newline belongs to line 2");
        assert_eq!(index.line_number(8), 3);
        assert_eq!(index.line_number(text.len()), 3);
    }

    #[test]
    fn trailing_newline_adds_an_empty_last_line() {
        let index = LineIndex::new("a\n");
        assert_eq!(index.line_count(), 2);
        assert_eq!(index.line_number(0), 1);
        assert_eq!(index.line_number(1), 1);
        assert_eq!(index.line_number(2), 2);
    }

    #[test]
    fn empty_text_is_one_empty_line() {
        let text = "";
        let index = LineIndex::new(text);
        assert_eq!(index.line_count(), 1);
        assert_eq!(index.line_number(0), 1);
        assert_eq!(index.line_text(text, 0), "");
    }

    #[test]
    fn returns_trimmed_line_text() {
        let text = "  first  \n\tsecond line\t\n";
        let index = LineIndex::new(text);
        assert_eq!(index.line_text(text, 0), "first");
        assert_eq!(index.line_text(text, 11), "second line");
        assert_eq!(index.line_text(text, text.len()), "");
    }

    #[test]
    fn strips_carriage_returns_from_crlf_lines() {
        let text = "alpha\r\nbeta\r\n";
        let index = LineIndex::new(text);
        assert_eq!(index.line_text(text, 0), "alpha");
        assert_eq!(index.line_text(text, 7), "beta");
        assert_eq!(index.line_number(7), 2);
    }

    #[test]
    fn multi_byte_characters_do_not_shift_line_numbers() {
        // Byte offsets are what matter: each CJK character is three bytes.
        let text = "第一行\n第二行的密钥 sk-proj-abc\n第三行\n";
        let key_offset = text.find("sk-proj").expect("key present");
        assert!(
            key_offset > text[..key_offset].chars().count(),
            "offset is bytes"
        );
        let index = LineIndex::new(text);
        assert_eq!(index.line_number(key_offset), 2);
        assert_eq!(
            index.line_text(text, key_offset),
            "第二行的密钥 sk-proj-abc"
        );
        assert_eq!(index.line_number(text.len()), 4);
    }

    #[test]
    fn bounds_are_clamped_to_the_text() {
        let text = "ab\ncd";
        let index = LineIndex::new(text);
        assert_eq!(index.line_bounds(text.len(), 99), (3, 5));
        assert_eq!(index.line_text(text, 99), "cd");
    }
}
