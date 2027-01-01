//! Text functions.

use crate::indexes::is_cjk;
use crate::sql::limits::{MAX_BUILT_LEN, join_within_limit};
use crate::sql::links::github_slug;
use crate::sql::pattern::{CharSet, compile_regex};
use crate::sql::value::Value;
use md5::Md5;
use regex::Regex;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

pub(super) fn lower(args: &[Value]) -> Value {
    str_fn(args, |s| s.to_lowercase())
}

pub(super) fn upper(args: &[Value]) -> Value {
    str_fn(args, |s| s.to_uppercase())
}

pub(super) fn length(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_text)
        .map(|s| Value::Int(s.chars().count() as i64))
        .unwrap_or(Value::Null)
}

pub(super) fn trim(args: &[Value]) -> Value {
    str_fn(args, |s| s.trim().to_string())
}

pub(super) fn btrim(args: &[Value]) -> Value {
    let chars = trim_char_set(args, 1);
    str_fn(args, |s| s.trim_matches(|c| chars.contains(c)).to_string())
}

pub(super) fn ltrim(args: &[Value]) -> Value {
    let chars = trim_char_set(args, 1);
    str_fn(args, |s| {
        s.trim_start_matches(|c| chars.contains(c)).to_string()
    })
}

pub(super) fn rtrim(args: &[Value]) -> Value {
    let chars = trim_char_set(args, 1);
    str_fn(args, |s| {
        s.trim_end_matches(|c| chars.contains(c)).to_string()
    })
}

/// Skips `NULL`s, unlike `||`.
pub(super) fn concat(args: &[Value]) -> Value {
    let parts = args.iter().filter(|v| !v.is_null()).map(Value::display);

    join_within_limit(parts, "").map_or(Value::Null, Value::str)
}

pub(super) fn concat_ws(args: &[Value]) -> Value {
    let sep = match args.first().and_then(Value::as_text) {
        Some(s) => s,
        None => return Value::Null,
    };
    let parts = args[1..]
        .iter()
        .filter(|v| !matches!(v, Value::Null))
        .map(Value::display);

    join_within_limit(parts, &sep).map_or(Value::Null, Value::str)
}

pub(super) fn replace(args: &[Value]) -> Value {
    if args.len() < 3 {
        return Value::Null;
    }

    match (args[0].as_text(), args[1].as_text(), args[2].as_text()) {
        (Some(s), Some(from), Some(to)) => {
            let found = s.matches(&*from).count();
            let len = (s.len() - found.saturating_mul(from.len()).min(s.len()))
                .saturating_add(found.saturating_mul(to.len()));

            if len > MAX_BUILT_LEN {
                return Value::Null;
            }

            Value::str(s.replace(&*from, &to))
        }
        _ => Value::Null,
    }
}

pub(super) fn regexp_like(args: &[Value]) -> Value {
    let (Some(s), Some(pat)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Bool(false);
    };
    compile_regex(&pat)
        .map(|re| Value::Bool(re.is_match(&s)))
        .unwrap_or(Value::Bool(false))
}

pub(super) fn regexp_replace(args: &[Value]) -> Value {
    if args.len() < 3 {
        return Value::Null;
    }

    // Every match is replaced, with or without `g`.
    let prefix = match args.get(3).map(Value::as_str) {
        None | Some(Some("" | "g")) => "",
        Some(Some("i" | "gi" | "ig")) => "(?i)",
        _ => return Value::Null,
    };

    match (args[0].as_text(), args[1].as_text(), args[2].as_text()) {
        (Some(s), Some(pat), Some(rep)) => compile_regex(&format!("{prefix}{pat}"))
            .and_then(|re| replace_within_limit(&re, &s, &rep))
            .map_or(Value::Null, Value::str),
        _ => Value::Null,
    }
}

/// `re.replace_all(s, rep)`, or `None` past [`MAX_BUILT_LEN`].
fn replace_within_limit(re: &Regex, s: &str, rep: &str) -> Option<String> {
    let references = rep.matches('$').count();
    let mut out = String::new();
    let mut end = 0;

    for caps in re.captures_iter(s) {
        let found = caps.get(0)?;
        // No group is longer than the whole match.
        let most = references
            .saturating_mul(found.len())
            .saturating_add(rep.len());

        if most > MAX_BUILT_LEN {
            return None;
        }

        out.push_str(&s[end..found.start()]);
        caps.expand(rep, &mut out);
        end = found.end();

        if out.len() > MAX_BUILT_LEN {
            return None;
        }
    }

    out.push_str(&s[end..]);
    (out.len() <= MAX_BUILT_LEN).then_some(out)
}

pub(super) fn regexp_extract(args: &[Value]) -> Value {
    let (Some(s), Some(pat)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };
    let group = args.get(2).and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
    compile_regex(&pat)
        .and_then(|re| re.captures(&s))
        .and_then(|caps| caps.get(group))
        .map(|m| Value::str(m.as_str().to_string()))
        .unwrap_or(Value::Null)
}

pub(super) fn regexp_count(args: &[Value]) -> Value {
    let (Some(s), Some(pat)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };
    compile_regex(&pat).map_or(
        Value::Null,
        |re| Value::Int(re.find_iter(&s).count() as i64),
    )
}

/// Every match, or its capture group `args[2]`, as a JSON array.
pub(super) fn regexp_extract_all(args: &[Value]) -> Value {
    let (Some(s), Some(pat)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };
    let group = args.get(2).map_or(Some(0), |g| {
        g.as_i64().and_then(|n| usize::try_from(n).ok())
    });
    let (Some(re), Some(group)) = (compile_regex(&pat), group) else {
        return Value::Null;
    };
    if group >= re.captures_len() {
        return Value::Null;
    }

    json_array(
        re.captures_iter(&s)
            .map(|caps| caps.get(group).map(|m| m.as_str())),
    )
}

pub(super) fn string_to_array(args: &[Value]) -> Value {
    let (Some(s), Some(delim)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };

    if s.is_empty() {
        json_strings(std::iter::empty())
    } else if delim.is_empty() {
        json_strings(std::iter::once(&*s))
    } else {
        json_strings(s.split(&*delim))
    }
}

/// `parts` as a JSON array, or `NULL` past [`MAX_BUILT_LEN`].
fn json_strings<'a>(parts: impl Iterator<Item = &'a str>) -> Value {
    json_array(parts.map(Some))
}

/// [`json_strings`] with `null` for each `None`.
fn json_array<'a>(parts: impl Iterator<Item = Option<&'a str>>) -> Value {
    let mut out = String::from("[");

    for part in parts {
        if out.len() > 1 {
            out.push(',');
        }

        out.push_str(&serde_json::Value::from(part).to_string());

        if out.len() >= MAX_BUILT_LEN {
            return Value::Null;
        }
    }

    out.push(']');
    Value::str(out)
}

/// Words separated by spaces, plus each CJK character as a word of its own.
/// Punctuation on its own, such as Markdown markers, is not a word.
pub(super) fn word_count(args: &[Value]) -> Value {
    let Some(s) = args.first().and_then(Value::as_text) else {
        return Value::Null;
    };
    let mut count = 0i64;
    let mut in_word = false;

    for c in s.chars() {
        if is_cjk(c) && c.is_alphanumeric() {
            count += 1;
            in_word = false;
        } else if c.is_whitespace() || is_cjk(c) {
            in_word = false;
        } else if c.is_alphanumeric() && !in_word {
            count += 1;
            in_word = true;
        }
    }

    Value::Int(count)
}

/// The GitHub-style `#fragment` of a heading, as link resolution reads it.
pub(super) fn slugify(args: &[Value]) -> Value {
    str_fn(args, github_slug)
}

pub(super) fn left(args: &[Value]) -> Value {
    str_int_fn(args, |s, n| {
        s.char_indices().nth(n).map_or(s, |(at, _)| &s[..at])
    })
}

pub(super) fn right(args: &[Value]) -> Value {
    str_int_fn(args, |s, n| match n.checked_sub(1) {
        Some(back) => s
            .char_indices()
            .nth_back(back)
            .map_or(s, |(at, _)| &s[at..]),
        None => "",
    })
}

pub(super) fn lpad(args: &[Value]) -> Value {
    pad_fn(args, true)
}

pub(super) fn rpad(args: &[Value]) -> Value {
    pad_fn(args, false)
}

pub(super) fn reverse(args: &[Value]) -> Value {
    str_fn(args, |s| s.chars().rev().collect())
}

pub(super) fn repeat(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (args[0].as_text(), args[1].as_i64()) {
        (Some(s), Some(n)) => {
            let times = n.max(0) as usize;

            if s.len().saturating_mul(times) > MAX_BUILT_LEN {
                return Value::Null;
            }

            Value::str(s.repeat(times))
        }
        _ => Value::Null,
    }
}

pub(super) fn initcap(args: &[Value]) -> Value {
    str_fn(args, |s| {
        s.split(' ')
            .map(|word| {
                let mut c = word.chars();

                match c.next() {
                    Some(first) => {
                        first.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()
                    }
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    })
}

pub(super) fn ascii(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_text)
        .and_then(|s| s.chars().next())
        .map(|c| Value::Int(c as i64))
        .unwrap_or(Value::Null)
}

pub(super) fn chr(args: &[Value]) -> Value {
    args.first()
        .and_then(|v| v.as_i64())
        .and_then(|n| u32::try_from(n).ok())
        .and_then(char::from_u32)
        .map(|c| Value::str(c.to_string()))
        .unwrap_or(Value::Null)
}

pub(super) fn instr(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (args[0].as_text(), args[1].as_text()) {
        (Some(haystack), Some(needle)) => {
            let position = (!needle.is_empty())
                .then(|| haystack.find(&*needle))
                .flatten()
                .map_or(0, |byte| haystack[..byte].chars().count() + 1);
            Value::Int(position as i64)
        }
        _ => Value::Null,
    }
}

pub(super) fn split_part(args: &[Value]) -> Value {
    if args.len() < 3 {
        return Value::Null;
    }

    match (args[0].as_text(), args[1].as_text(), args[2].as_i64()) {
        (Some(s), Some(delim), Some(n)) if n > 0 => s
            .split(&*delim)
            .nth((n - 1) as usize)
            .map(|p| Value::str(p.to_string()))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

pub(super) fn translate(args: &[Value]) -> Value {
    let [s, from, to] = args else {
        return Value::Null;
    };
    let (Some(s), Some(from), Some(to)) = (s.as_text(), from.as_text(), to.as_text()) else {
        return Value::Null;
    };
    let mut to = to.chars();
    let mut replacements: FxHashMap<char, Option<char>> = FxHashMap::default();

    for c in from.chars() {
        let replacement = to.next();
        // The first of a repeated character counts.
        replacements.entry(c).or_insert(replacement);
    }

    let replaced = s
        .chars()
        .filter_map(|c| replacements.get(&c).copied().unwrap_or(Some(c)));

    Value::str(replaced.collect::<String>())
}

pub(super) fn octet_length(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_text)
        .map_or(Value::Null, |s| Value::Int(s.len() as i64))
}

pub(super) fn starts_with(args: &[Value]) -> Value {
    affix_fn(args, |s, a| s.starts_with(a))
}

pub(super) fn ends_with(args: &[Value]) -> Value {
    affix_fn(args, |s, a| s.ends_with(a))
}

pub(super) fn contains(args: &[Value]) -> Value {
    affix_fn(args, |s, part| s.contains(part))
}

/// The longest text, in characters, `levenshtein` compares: its cost is the
/// product of both lengths.
const MAX_LEVENSHTEIN_LEN: usize = 10_000;

/// The fewest single-character edits between two strings.
pub(super) fn levenshtein(args: &[Value]) -> Value {
    let [a, b] = args else {
        return Value::Null;
    };
    let (Some(a), Some(b)) = (a.as_text(), b.as_text()) else {
        return Value::Null;
    };
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());

    if a.len().max(b.len()) > MAX_LEVENSHTEIN_LEN {
        return Value::Null;
    }

    let mut distances: Vec<usize> = (0..=b.len()).collect();

    for (i, x) in a.iter().enumerate() {
        let mut diagonal = i;
        distances[0] = i + 1;

        for (j, y) in b.iter().enumerate() {
            let above = distances[j + 1];
            distances[j + 1] = (above + 1)
                .min(distances[j] + 1)
                .min(diagonal + usize::from(x != y));
            diagonal = above;
        }
    }

    Value::Int(distances[b.len()] as i64)
}

/// The SHA-256 of the text, in lowercase hexadecimal.
pub(super) fn sha256(args: &[Value]) -> Value {
    str_fn(args, |s| hex(&Sha256::digest(s)))
}

/// The MD5 of the text, in lowercase hexadecimal.
pub(super) fn md5(args: &[Value]) -> Value {
    str_fn(args, |s| hex(&Md5::digest(s)))
}

/// The bytes of the text, in uppercase hexadecimal.
pub(super) fn hex_text(args: &[Value]) -> Value {
    str_fn(args, |s| hex(s.as_bytes()).to_ascii_uppercase())
}

/// The text that hexadecimal digits spell; `NULL` unless it is UTF-8.
pub(super) fn unhex(args: &[Value]) -> Value {
    let bytes = || {
        let digits = args.first()?.as_text()?;
        let digits = digits.as_bytes();

        if !digits.len().is_multiple_of(2) {
            return None;
        }

        let digit = |d: u8| char::from(d).to_digit(16);
        digits
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok())
            .collect::<Option<Vec<u8>>>()
    };

    bytes()
        .and_then(|b| String::from_utf8(b).ok())
        .map_or(Value::Null, Value::str)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The text between the matches, as a JSON array.
pub(super) fn regexp_split_to_array(args: &[Value]) -> Value {
    let (Some(s), Some(pat)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };

    compile_regex(&pat).map_or(Value::Null, |re| json_strings(re.split(&s)))
}

fn affix_fn(args: &[Value], f: fn(&str, &str) -> bool) -> Value {
    match (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) {
        (Some(s), Some(affix)) => Value::Bool(f(&s, &affix)),
        _ => Value::Null,
    }
}

/// Bounds the padding a `format` specifier can ask for.
const MAX_FORMAT_WIDTH: usize = 10_000;

/// `%s`, `%d`, `%f`, `%.Nf` and `%%`, with a width and the `-` and `0` flags.
/// Any other specifier, or a missing argument, gives `NULL`.
pub(super) fn format_value(args: &[Value]) -> Value {
    let Some(format) = args.first().and_then(Value::as_text) else {
        return Value::Null;
    };
    let mut rest = args[1..].iter();
    let mut chars = format.chars().peekable();
    let mut out = String::new();

    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }

        if chars.next_if_eq(&'%').is_some() {
            out.push('%');
            continue;
        }

        let (mut left, mut zero) = (false, false);

        while let Some(flag) = chars.next_if(|c| matches!(c, '-' | '0')) {
            left |= flag == '-';
            zero |= flag == '0';
        }

        let mut number = || {
            let mut n = 0usize;

            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                n = (n * 10 + d as usize).min(MAX_FORMAT_WIDTH);
                chars.next();
            }

            n
        };
        let width = number();
        let precision = chars.next_if_eq(&'.').map(|_| {
            let mut n = 0usize;

            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                n = (n * 10 + d as usize).min(MAX_FORMAT_WIDTH);
                chars.next();
            }

            n
        });
        let (Some(kind), Some(value)) = (chars.next(), rest.next()) else {
            return Value::Null;
        };
        let text = match kind {
            _ if value.is_null() => String::new(),
            's' => {
                let text = value.display();
                precision.map_or_else(|| text.clone(), |p| text.chars().take(p).collect())
            }
            'd' | 'i' => match value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)) {
                Some(n) => n.to_string(),
                None => return Value::Null,
            },
            'f' => match value.as_f64() {
                Some(f) => format!("{f:.*}", precision.unwrap_or(6)),
                None => return Value::Null,
            },
            _ => return Value::Null,
        };
        let pad = width.saturating_sub(text.chars().count());

        if left {
            out.push_str(&text);
            out.extend(std::iter::repeat_n(' ', pad));
        } else if zero && kind != 's' {
            let (sign, digits) = text.split_at(usize::from(text.starts_with('-')));
            out.push_str(sign);
            out.extend(std::iter::repeat_n('0', pad));
            out.push_str(digits);
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out.push_str(&text);
        }

        if out.len() > MAX_BUILT_LEN {
            return Value::Null;
        }
    }

    Value::str(out)
}

fn str_fn(args: &[Value], f: impl Fn(&str) -> String) -> Value {
    args.first()
        .and_then(Value::as_text)
        .map(|s| Value::str(f(&s)))
        .unwrap_or(Value::Null)
}

/// `f` of a string and a count, where a negative count is zero.
fn str_int_fn(args: &[Value], f: impl for<'s> Fn(&'s str, usize) -> &'s str) -> Value {
    match (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_i64),
    ) {
        (Some(s), Some(n)) => Value::str(f(&s, n.max(0) as usize)),
        _ => Value::Null,
    }
}

/// The characters TRIM/LTRIM/RTRIM strip, whitespace unless given.
fn trim_char_set(args: &[Value], chars_idx: usize) -> CharSet {
    let given = args.get(chars_idx).and_then(Value::as_text);

    CharSet::new(given.map_or_else(|| vec![' ', '\t', '\n', '\r'], |s| s.chars().collect()))
}

fn pad_fn(args: &[Value], left: bool) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    let s = match args[0].as_text() {
        Some(s) => s,
        None => return Value::Null,
    };
    let target_len = match args[1].as_i64() {
        Some(n) => n.max(0) as usize,
        None => return Value::Null,
    };

    if target_len > MAX_BUILT_LEN {
        return Value::Null;
    }

    let pad_str = args.get(2).and_then(Value::as_text);
    let pad_str = pad_str.as_deref().unwrap_or(" ");
    let mut chars: Vec<char> = s.chars().collect();

    if chars.len() >= target_len {
        chars.truncate(target_len);
        return Value::str(chars.into_iter().collect::<String>());
    }

    if pad_str.is_empty() {
        return Value::str(s.to_string());
    }

    let pad_chars: Vec<char> = pad_str.chars().collect();
    let needed = target_len - chars.len();
    let padding: Vec<char> = pad_chars.iter().cycle().take(needed).copied().collect();

    if left {
        Value::str(padding.into_iter().chain(chars).collect::<String>())
    } else {
        chars.extend(padding);
        Value::str(chars.into_iter().collect::<String>())
    }
}
