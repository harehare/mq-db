//! Regex and `LIKE` matching.

use super::limits;
use memchr::memmem::Finder;
use regex::Regex;
use rustc_hash::FxHashMap;
use std::cell::RefCell;

thread_local! {
    static REGEX_CACHE: std::cell::RefCell<FxHashMap<String, Option<std::rc::Rc<Regex>>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

/// Bounds the cache: patterns may come from a column.
const MAX_CACHED_REGEXES: usize = 256;

pub(super) fn compile_regex(pattern: &str) -> Option<std::rc::Rc<Regex>> {
    REGEX_CACHE.with_borrow_mut(|cache| {
        if let Some(cached) = cache.get(pattern) {
            return cached.clone();
        }

        if cache.len() >= MAX_CACHED_REGEXES {
            cache.clear();
        }

        let compiled = Regex::new(pattern).ok().map(std::rc::Rc::new);
        cache.insert(pattern.to_string(), compiled.clone());
        compiled
    })
}

/// The regex of a `SIMILAR TO` pattern: `%` and `_` as in `LIKE`, plus `|`, `*`,
/// `+`, `?`, `{}`, `()` and `[]`. It matches the whole text and minds case.
pub(super) fn similar_to_regex(pattern: &str, escape: Option<char>) -> String {
    let mut out = String::from("(?s)^(?:");
    let mut in_set = false;
    let mut chars = pattern.chars();

    while let Some(c) = chars.next() {
        match c {
            _ if Some(c) == escape => {
                let literal = chars.next().unwrap_or(c);
                out.push_str(&regex::escape(literal.encode_utf8(&mut [0; 4])));
            }
            ']' => {
                in_set = false;
                out.push(c);
            }
            '\\' => out.push_str("\\\\"),
            _ if in_set => out.push(c),
            '[' => {
                in_set = true;
                out.push(c);
            }
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            '.' | '^' | '$' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }

    out.push_str(")$");
    out
}

/// Calls `f` with `s` in lower case, reusing one buffer per thread for ASCII.
fn with_lowercase<R>(s: &str, f: impl FnOnce(&str) -> R) -> R {
    thread_local! {
        static BUFFER: RefCell<String> = const { RefCell::new(String::new()) };
    }

    if !s.is_ascii() {
        return f(&s.to_lowercase());
    }

    BUFFER.with_borrow_mut(|buffer| {
        buffer.clear();
        buffer.push_str(s);
        buffer.make_ascii_lowercase();
        f(buffer)
    })
}

/// The characters a trim strips, looked up without going through them all.
pub(super) struct CharSet(Vec<char>);

impl CharSet {
    pub(super) fn new(mut chars: Vec<char>) -> Self {
        chars.sort_unstable();
        chars.dedup();
        Self(chars)
    }

    pub(super) fn contains(&self, c: char) -> bool {
        self.0.binary_search(&c).is_ok()
    }
}

/// Past this many characters, each place a segment is tried at may be slow.
const LONG_SEGMENT: usize = 64;

/// The part of a `LIKE` pattern between two `%`.
enum Segment {
    Text(Box<Finder<'static>>),
    /// Holds a `_`, kept as `None`.
    Chars(Vec<Option<char>>),
}

impl Segment {
    fn new(chars: Vec<Option<char>>) -> Self {
        match chars.iter().copied().collect::<Option<String>>() {
            Some(text) => Self::Text(Box::new(Finder::new(&text).into_owned())),
            None => Self::Chars(chars),
        }
    }

    /// The bytes it matches at the start of `s`.
    fn match_start(&self, s: &str) -> Option<usize> {
        match self {
            Self::Text(text) => {
                let text = text.needle();
                s.as_bytes().starts_with(text).then_some(text.len())
            }
            Self::Chars(chars) => {
                let mut rest = s.chars();

                for want in chars {
                    let c = rest.next()?;

                    if want.is_some_and(|w| w != c) {
                        return None;
                    }
                }

                Some(s.len() - rest.as_str().len())
            }
        }
    }

    /// Where its first match in `s` ends.
    fn find_end(&self, s: &str) -> Option<usize> {
        match self {
            Self::Text(text) => text.find(s.as_bytes()).map(|at| at + text.needle().len()),
            Self::Chars(chars) => {
                let long = chars.len() > LONG_SEGMENT;

                for (at, _) in s.char_indices() {
                    // The row loop then reports why it stopped.
                    if long && limits::stop() {
                        return None;
                    }

                    if let Some(len) = self.match_start(&s[at..]) {
                        return Some(at + len);
                    }
                }

                None
            }
        }
    }

    fn matches_end(&self, s: &str) -> bool {
        match self {
            Self::Text(text) => s.as_bytes().ends_with(text.needle()),
            Self::Chars(chars) => s
                .char_indices()
                .nth_back(chars.len() - 1)
                .is_some_and(|(at, _)| self.match_start(&s[at..]).is_some()),
        }
    }
}

/// A case-insensitive `LIKE` pattern: `%` is any text and `_` any character.
pub(super) struct LikePattern(Vec<Segment>);

impl LikePattern {
    /// `escape` makes the character after it literal.
    pub(super) fn new(pattern: &str, escape: Option<char>) -> Self {
        let escape = escape.and_then(|c| c.to_lowercase().next());
        let pattern = pattern.to_lowercase();
        let mut chars = pattern.chars();
        let mut segments = Vec::new();
        let mut current = Vec::new();

        while let Some(c) = chars.next() {
            match c {
                _ if Some(c) == escape => current.push(Some(chars.next().unwrap_or(c))),
                '%' => segments.push(Segment::new(std::mem::take(&mut current))),
                '_' => current.push(None),
                c => current.push(Some(c)),
            }
        }

        segments.push(Segment::new(current));
        Self(segments)
    }

    /// Takes the first match of each segment in turn, so it never backtracks.
    pub(super) fn matches(&self, s: &str) -> bool {
        with_lowercase(s, |s| self.matches_lowercase(s))
    }

    fn matches_lowercase(&self, s: &str) -> bool {
        let Some((first, rest)) = self.0.split_first() else {
            return false;
        };
        let Some(mut at) = first.match_start(s) else {
            return false;
        };
        let Some((last, middle)) = rest.split_last() else {
            return at == s.len();
        };

        for segment in middle {
            match segment.find_end(&s[at..]) {
                Some(end) => at += end,
                None => return false,
            }
        }

        last.matches_end(&s[at..])
    }
}

#[cfg(test)]
mod tests {
    use super::LikePattern;
    use proptest::prelude::*;
    use rstest::rstest;

    #[rstest]
    #[case("%parser%index%", "The Parser builds an INDEX", true)]
    #[case("%parser%index%", "index then parser", false)]
    #[case("abc", "ABC", true)]
    #[case("%é%", "CAFÉ", true)]
    #[case("a_c%", "AbCdef", true)]
    #[case("%abc", "ab", false)]
    #[case("", "", true)]
    fn matches_ignoring_case(#[case] pattern: &str, #[case] text: &str, #[case] expected: bool) {
        let pattern = LikePattern::new(pattern, None);

        // Twice, as the second call reuses the lowercase buffer.
        assert_eq!(pattern.matches(text), expected);
        assert_eq!(pattern.matches(text), expected);
    }

    /// The definition of `LIKE`, by brute force.
    fn reference(s: &[char], p: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('%', rest)) => (0..=s.len()).any(|i| reference(&s[i..], rest)),
            Some((c, rest)) => s
                .split_first()
                .is_some_and(|(h, t)| (*c == '_' || c == h) && reference(t, rest)),
        }
    }

    proptest! {
        #[test]
        fn like_agrees_with_its_definition(s in "[abあ]{0,8}", p in "[abあ%_]{0,7}") {
            let chars = |s: &str| s.chars().collect::<Vec<_>>();
            prop_assert_eq!(
                LikePattern::new(&p, None).matches(&s),
                reference(&chars(&s), &chars(&p))
            );
        }
    }

    #[test]
    fn an_escaped_wildcard_is_literal() {
        let like = |s, p| LikePattern::new(p, Some('!')).matches(s);

        assert!(like("50%", "50!%"));
        assert!(!like("500", "50!%"));
        assert!(like("A_b", "a!__"));
        assert!(!like("axb", "a!_b"));
    }
}
