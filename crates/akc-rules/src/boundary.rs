//! Translation of Python's fixed-width negative lookaround into boundary checks.
//!
//! The frozen rule set keeps the Python `re` patterns verbatim, including the
//! leading negative lookbehind `(?<![CLASS])`. The Rust `regex` crate has no
//! lookaround support, so the engine removes the two lookaround shapes that can
//! be expressed exactly and checks the adjacent character after a match:
//!
//! * leading `(?<![CLASS])` — the character before the match must not be in
//!   `CLASS`;
//! * trailing `(?![CLASS])` — the character after the match must not be in
//!   `CLASS`.
//!
//! Both checks succeed at the start/end of the haystack, exactly like a Python
//! lookbehind/lookahead at the edge. Any other lookaround is rejected instead of
//! being silently dropped: dropping it would widen the candidate set.

use regex::Regex;

/// A lookaround that cannot be translated into an adjacent-character check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LookaroundIssue {
    /// Human-readable shape, used in the loader's error message.
    pub(crate) kind: &'static str,
    /// Byte offset inside the translated regex body.
    pub(crate) offset: usize,
}

/// The regex body plus the boundary predicates stripped from it.
pub(crate) struct PatternParts {
    /// Pattern with the leading/trailing lookaround removed.
    pub(crate) body: String,
    /// Predicate from `(?<![CLASS])`.
    pub(crate) leading: Option<CharClass>,
    /// Predicate from `(?![CLASS])`.
    pub(crate) trailing: Option<CharClass>,
}

/// A single-character class used as a boundary predicate.
///
/// The frozen rule classes are ASCII-only, so membership is a table lookup on
/// the hot path; the compiled regex is kept for non-ASCII characters and for
/// classes a custom rule set might add.
pub(crate) struct CharClass {
    matcher: Regex,
    /// Membership of every ASCII character, filled at load time.
    ascii: [bool; 128],
    /// Matches one character *outside* the class, used to skip runs of class
    /// characters in one pass. `None` when the class is negated (`[^...]`), in
    /// which case the caller falls back to a one-character step.
    complement: Option<Regex>,
}

impl CharClass {
    fn new(body: &str) -> Result<Self, BoundaryError> {
        // `\A`/`\z` force the class to consume the whole (one-character)
        // haystack; without them `[a-z]` would accept any single char.
        let matcher = Regex::new(&format!(r"\A[{body}]\z"))
            .map_err(|source| BoundaryError::Class { source })?;
        // `[^body]` is only a valid complement when `body` is a positive class;
        // a `^` in the body means the predicate is already negated.
        let complement = if body.starts_with('^') || body.is_empty() {
            None
        } else {
            Regex::new(&format!("[^{body}]")).ok()
        };
        let mut ascii = [false; 128];
        let mut buffer = [0_u8; 4];
        for (byte, slot) in ascii.iter_mut().enumerate() {
            let encoded = char::from(byte as u8).encode_utf8(&mut buffer);
            *slot = matcher.is_match(encoded);
        }
        Ok(Self {
            matcher,
            ascii,
            complement,
        })
    }

    /// Whether `c` belongs to the class.
    pub(crate) fn matches(&self, c: char) -> bool {
        if c.is_ascii() {
            return self.ascii[c as usize];
        }
        let mut buffer = [0_u8; 4];
        self.matcher.is_match(c.encode_utf8(&mut buffer))
    }

    /// The end of the first character at or after `from` that is *outside* the
    /// class, or `None` when the rest of `text` only holds class characters.
    ///
    /// Used to jump over a run of class characters: every match start inside
    /// such a run fails the look-behind, so Python's one-character-at-a-time
    /// scan can be collapsed into a single search.
    pub(crate) fn next_outside(&self, text: &str, from: usize) -> Option<usize> {
        let complement = self.complement.as_ref()?;
        complement.find_at(text, from).map(|found| found.end())
    }

    /// Whether the class has a compiled complement (a positive class body).
    pub(crate) fn can_skip(&self) -> bool {
        self.complement.is_some()
    }
}

/// Failure while stripping lookaround from one rule pattern.
#[derive(Debug)]
pub(crate) enum BoundaryError {
    /// The lookaround shape is not translatable.
    Lookaround(LookaroundIssue),
    /// The stripped class itself does not compile as a Rust regex.
    Class { source: regex::Error },
}

/// Strip a leading `(?<![CLASS])` and a trailing `(?![CLASS])` from `pattern`.
pub(crate) fn translate(pattern: &str) -> Result<PatternParts, BoundaryError> {
    let (leading, rest) = strip_leading(pattern)?;
    let (trailing, body) = strip_trailing(rest)?;
    if let Some(issue) = find_lookaround(body) {
        return Err(BoundaryError::Lookaround(issue));
    }
    Ok(PatternParts {
        body: body.to_owned(),
        leading,
        trailing,
    })
}

fn strip_leading(pattern: &str) -> Result<(Option<CharClass>, &str), BoundaryError> {
    let Some(rest) = pattern.strip_prefix("(?<!") else {
        return Ok((None, pattern));
    };
    let Some((class_body, after_class)) = parse_class(rest) else {
        return Err(BoundaryError::Lookaround(LookaroundIssue {
            kind: "negative lookbehind that is not a single-character class",
            offset: 0,
        }));
    };
    let Some(after) = after_class.strip_prefix(')') else {
        return Err(BoundaryError::Lookaround(LookaroundIssue {
            kind: "negative lookbehind with trailing syntax",
            offset: 0,
        }));
    };
    let class = CharClass::new(class_body)?;
    Ok((Some(class), after))
}

fn strip_trailing(pattern: &str) -> Result<(Option<CharClass>, &str), BoundaryError> {
    let Some(start) = pattern.rfind("(?!") else {
        return Ok((None, pattern));
    };
    // `(?!` is followed by the opening bracket of the class.
    let rest = &pattern[start + "(?!".len()..];
    let Some((class_body, after_class)) = parse_class(rest) else {
        return Err(BoundaryError::Lookaround(LookaroundIssue {
            kind: "negative lookahead that is not a single-character class",
            offset: start,
        }));
    };
    // Only a lookahead that ends the pattern is translatable. Anything else is
    // left in the body so `find_lookaround` reports it explicitly.
    if after_class != ")" {
        return Ok((None, pattern));
    }
    let class = CharClass::new(class_body)?;
    Ok((Some(class), &pattern[..start]))
}

/// Parse a bracket class at the start of `input`, returning its body (without
/// the brackets) and the remainder after the closing `]`.
fn parse_class(input: &str) -> Option<(&str, &str)> {
    let content = input.strip_prefix('[')?;
    let mut chars = content.char_indices();
    // `[^...]` is a class too; the `^` does not become its first member.
    if content.starts_with('^') {
        chars.next();
    }
    let mut escaped = false;
    let mut first_content = true;
    for (offset, c) in chars {
        let at = offset + 1;
        if escaped {
            escaped = false;
            first_content = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            // A `]` in the first content position is a literal in Python classes.
            ']' if !first_content => return Some((&input[1..at], &input[at + 1..])),
            _ => {}
        }
        first_content = false;
    }
    None
}

/// Find any remaining lookaround construct in `pattern`.
fn find_lookaround(pattern: &str) -> Option<LookaroundIssue> {
    let bytes = pattern.as_bytes();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'\\' {
            // Skip the escaped character; it cannot start a group.
            index += 2;
            continue;
        }
        if bytes[index] == b'(' && bytes[index + 1] == b'?' {
            match bytes[index + 2] {
                b'=' => {
                    return Some(LookaroundIssue {
                        kind: "positive lookahead",
                        offset: index,
                    });
                }
                b'!' => {
                    return Some(LookaroundIssue {
                        kind: "negative lookahead",
                        offset: index,
                    });
                }
                b'<' if index + 3 < bytes.len()
                    && (bytes[index + 3] == b'=' || bytes[index + 3] == b'!') =>
                {
                    let kind = if bytes[index + 3] == b'=' {
                        "positive lookbehind"
                    } else {
                        "negative lookbehind that is not a single-character class"
                    };
                    return Some(LookaroundIssue {
                        kind,
                        offset: index,
                    });
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_leading_lookbehind() {
        let parts = translate(r"(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{20,}").expect("translates");
        assert_eq!(parts.body, r"sk-[A-Za-z0-9_-]{20,}");
        let class = parts.leading.expect("leading class");
        assert!(class.matches('x'));
        assert!(class.matches('_'));
        assert!(!class.matches(' '));
        assert!(parts.trailing.is_none());
    }

    #[test]
    fn strips_both_negative_assertions() {
        let parts =
            translate(r"(?<![A-Fa-f0-9])[a-fA-F0-9]{32}(?![A-Fa-f0-9])").expect("translates");
        assert_eq!(parts.body, r"[a-fA-F0-9]{32}");
        let leading = parts.leading.expect("leading class");
        assert!(leading.matches('a'));
        assert!(!leading.matches('g'));
        let trailing = parts.trailing.expect("trailing class");
        assert!(trailing.matches('f'));
        assert!(!trailing.matches('g'));
    }

    #[test]
    fn rejects_unsupported_lookaround() {
        assert!(matches!(
            translate(r"(?=sk-)sk-"),
            Err(BoundaryError::Lookaround(LookaroundIssue {
                kind: "positive lookahead",
                ..
            }))
        ));
        assert!(matches!(
            translate(r"(?<=x)sk-"),
            Err(BoundaryError::Lookaround(LookaroundIssue {
                kind: "positive lookbehind",
                ..
            }))
        ));
        assert!(matches!(
            translate(r"sk-(?<!x)"),
            Err(BoundaryError::Lookaround(LookaroundIssue {
                kind: "negative lookbehind that is not a single-character class",
                ..
            }))
        ));
        assert!(matches!(
            translate(r"(?<!foo)bar"),
            Err(BoundaryError::Lookaround(LookaroundIssue {
                kind: "negative lookbehind that is not a single-character class",
                ..
            }))
        ));
        assert!(matches!(
            translate(r"bar(?![A-Z])tail"),
            Err(BoundaryError::Lookaround(LookaroundIssue {
                kind: "negative lookahead",
                ..
            }))
        ));
    }

    #[test]
    fn keeps_escaped_parentheses_as_literals() {
        let parts = translate(r"\(not-an?\=lookaround\)").expect("translates");
        assert_eq!(parts.body, r"\(not-an?\=lookaround\)");
    }
}
