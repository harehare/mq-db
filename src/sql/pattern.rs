//! Regex and `LIKE` matching.

use regex::Regex;
use rustc_hash::FxHashMap;

thread_local! {
    static REGEX_CACHE: std::cell::RefCell<FxHashMap<String, Option<std::rc::Rc<Regex>>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

pub(super) fn compile_regex(pattern: &str) -> Option<std::rc::Rc<Regex>> {
    REGEX_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(pattern.to_string())
            .or_insert_with(|| Regex::new(pattern).ok().map(std::rc::Rc::new))
            .clone()
    })
}

/// One element of a `LIKE` pattern.
#[derive(Clone, Copy, PartialEq)]
enum Tok {
    Any,
    One,
    Lit(char),
}

// LIKE pattern matching (% = .*, _ = any char); `escape` makes the next
// character literal.
pub(super) fn like_match_str(s: &str, pattern: &str, escape: Option<char>) -> bool {
    let s: Vec<char> = s.to_lowercase().chars().collect();
    let escape = escape.and_then(|c| c.to_lowercase().next());
    let mut p = Vec::new();
    let mut chars = pattern
        .to_lowercase()
        .chars()
        .collect::<Vec<_>>()
        .into_iter();
    while let Some(c) = chars.next() {
        p.push(match c {
            _ if Some(c) == escape => chars.next().map_or(Tok::Lit(c), Tok::Lit),
            '%' => Tok::Any,
            '_' => Tok::One,
            c => Tok::Lit(c),
        });
    }

    like_dp(&s, &p, 0, 0)
}

fn like_dp(s: &[char], p: &[Tok], si: usize, pi: usize) -> bool {
    if pi == p.len() {
        return si == s.len();
    }

    if p[pi] == Tok::Any {
        let mut npi = pi + 1;

        while npi < p.len() && p[npi] == Tok::Any {
            npi += 1;
        }

        for k in si..=s.len() {
            if like_dp(s, p, k, npi) {
                return true;
            }
        }

        return false;
    }

    if si >= s.len() {
        return false;
    }

    let matches = match p[pi] {
        Tok::One => true,
        Tok::Lit(c) => c == s[si],
        Tok::Any => unreachable!(),
    };
    matches && like_dp(s, p, si + 1, pi + 1)
}
