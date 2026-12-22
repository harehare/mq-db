//! Built-in scalar function dispatch.

use super::datetime::{
    current_datetime_utc, eval_date, eval_date_add, eval_date_diff, eval_date_trunc, eval_strftime,
    eval_unixepoch,
};
use super::fts::{BM25_CORPUS, query_tokenizer};
use super::pattern::compile_regex;
use super::value::Value;
use crate::indexes::{for_each_token, match_ranges, tokenize};
use crate::search::window_around;
use mq_lang::{CompiledProgram, DefaultEngine, parse_markdown_input};
use rustc_hash::FxHashMap;

/// A scalar function over its evaluated arguments.
pub(super) type ScalarFn = fn(&[Value]) -> Value;

/// The implementation of the function `name` (lowercase). This is the only list
/// of scalar functions: a name is supported exactly when it has an arm here.
pub(super) fn scalar_function(name: &str) -> Option<ScalarFn> {
    let function: ScalarFn = match name {
        "under" => |args| {
            if args.len() < 4 {
                return Value::Bool(false);
            }

            let (pre, post) = (args[0].as_i64().unwrap_or(0), args[1].as_i64().unwrap_or(0));
            let (ap, aq) = (args[2].as_i64().unwrap_or(0), args[3].as_i64().unwrap_or(0));
            Value::Bool(pre > ap && post < aq)
        },
        "json_extract" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            let json = args[0].as_str().unwrap_or("");
            let path = args[1].as_str().unwrap_or("");
            extract_json_path(json, path)
        },
        "cosine_similarity" => |args| vector_metric(args, cosine),
        "dot_product" => |args| vector_metric(args, |a, b| Value::Float(dot(a, b))),
        "l2_distance" => |args| vector_metric(args, l2_distance),
        "mq" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_str()) {
                (Some(program), Some(content)) => eval_mq_scalar(program, content),
                _ => Value::Null,
            }
        },
        "match" => |args| {
            let (Some(content), Some(query)) = (
                args.first().and_then(Value::as_str),
                args.get(1).and_then(Value::as_str),
            ) else {
                return Value::Bool(false);
            };
            let query_terms = tokenize(query, query_tokenizer());

            if query_terms.is_empty() {
                return Value::Bool(false);
            }

            let mut found = vec![false; query_terms.len()];
            for_each_token(content, query_tokenizer(), |tok| {
                for (hit, q) in found.iter_mut().zip(&query_terms) {
                    if q == tok {
                        *hit = true;
                    }
                }
            });
            Value::Bool(found.iter().all(|&h| h))
        },
        "score" => |args| {
            let (Some(content), Some(query)) = (
                args.first().and_then(Value::as_str),
                args.get(1).and_then(Value::as_str),
            ) else {
                return Value::Float(0.0);
            };
            let query_terms = tokenize(query, query_tokenizer());

            if query_terms.is_empty() {
                return Value::Float(0.0);
            }

            // Term frequency over content length, not BM25: one row has no corpus stats.
            let mut counts = vec![0u32; query_terms.len()];
            let mut total = 0u32;
            for_each_token(content, query_tokenizer(), |tok| {
                total += 1;

                for (count, q) in counts.iter_mut().zip(&query_terms) {
                    if q == tok {
                        *count += 1;
                    }
                }
            });
            if total == 0 {
                return Value::Float(0.0);
            }

            let hits: f64 = counts.iter().map(|&c| f64::from(c)).sum();
            Value::Float(hits / f64::from(total))
        },
        "bm25" => |args| {
            let (Some(content), Some(query)) = (
                args.first().and_then(Value::as_str),
                args.get(1).and_then(Value::as_str),
            ) else {
                return Value::Float(0.0);
            };
            let score = BM25_CORPUS.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|corpus| corpus.score(content, query))
            });
            Value::Float(score.unwrap_or(0.0))
        },
        "highlight" => |args| mark_matches(args, 2, None),
        "snippet" => |args| {
            let window = match args.get(2) {
                None => Some(DEFAULT_SNIPPET_CHARS),
                Some(v) => v.as_i64().and_then(|n| usize::try_from(n).ok()),
            };
            window.map_or(Value::Null, |w| mark_matches(args, 3, Some(w)))
        },
        "lower" => |args| str_fn(args, |s| s.to_lowercase()),
        "upper" => |args| str_fn(args, |s| s.to_uppercase()),
        "length" | "len" | "char_length" | "character_length" => |args| {
            args.first()
                .and_then(|v| v.as_str())
                .map(|s| Value::Int(s.chars().count() as i64))
                .unwrap_or(Value::Null)
        },
        "trim" => |args| str_fn(args, |s| s.trim().to_string()),
        "ltrim" => |args| {
            let chars = trim_char_set(args, 1);
            str_fn(args, |s| {
                s.trim_start_matches(|c| chars.contains(&c)).to_string()
            })
        },
        "rtrim" => |args| {
            let chars = trim_char_set(args, 1);
            str_fn(args, |s| {
                s.trim_end_matches(|c| chars.contains(&c)).to_string()
            })
        },
        "concat" => |args| {
            Value::str(
                args.iter()
                    .map(|v| v.display())
                    .collect::<Vec<_>>()
                    .join(""),
            )
        },
        "concat_ws" => |args| {
            let sep = match args.first().and_then(|v| v.as_str()) {
                Some(s) => s,
                None => return Value::Null,
            };
            Value::str(
                args[1..]
                    .iter()
                    .filter(|v| !matches!(v, Value::Null))
                    .map(|v| v.display())
                    .collect::<Vec<_>>()
                    .join(sep),
            )
        },
        "replace" => |args| {
            if args.len() < 3 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_str(), args[2].as_str()) {
                (Some(s), Some(from), Some(to)) => Value::str(s.replace(from, to)),
                _ => Value::Null,
            }
        },
        "regexp_like" => |args| {
            let (Some(s), Some(pat)) = (
                args.first().and_then(Value::as_str),
                args.get(1).and_then(Value::as_str),
            ) else {
                return Value::Bool(false);
            };
            compile_regex(pat)
                .map(|re| Value::Bool(re.is_match(s)))
                .unwrap_or(Value::Bool(false))
        },
        "regexp_replace" => |args| {
            if args.len() < 3 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_str(), args[2].as_str()) {
                (Some(s), Some(pat), Some(rep)) => compile_regex(pat)
                    .map(|re| Value::str(re.replace_all(s, rep).into_owned()))
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            }
        },
        "regexp_extract" => |args| {
            let (Some(s), Some(pat)) = (
                args.first().and_then(Value::as_str),
                args.get(1).and_then(Value::as_str),
            ) else {
                return Value::Null;
            };
            let group = args.get(2).and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            compile_regex(pat)
                .and_then(|re| re.captures(s))
                .and_then(|caps| caps.get(group))
                .map(|m| Value::str(m.as_str().to_string()))
                .unwrap_or(Value::Null)
        },
        "left" => |args| {
            str_int_fn(args, |chars, n| {
                chars[..(n.max(0) as usize).min(chars.len())]
                    .iter()
                    .collect()
            })
        },
        "right" => |args| {
            str_int_fn(args, |chars, n| {
                let n = (n.max(0) as usize).min(chars.len());
                chars[chars.len() - n..].iter().collect()
            })
        },
        "lpad" => |args| pad_fn(args, true),
        "rpad" => |args| pad_fn(args, false),
        "reverse" => |args| str_fn(args, |s| s.chars().rev().collect()),
        "repeat" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_i64()) {
                (Some(s), Some(n)) => Value::str(s.repeat(n.max(0) as usize)),
                _ => Value::Null,
            }
        },
        "initcap" => |args| {
            str_fn(args, |s| {
                s.split(' ')
                    .map(|word| {
                        let mut c = word.chars();

                        match c.next() {
                            Some(first) => {
                                first.to_uppercase().collect::<String>()
                                    + &c.as_str().to_lowercase()
                            }
                            None => String::new(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        },
        "ascii" => |args| {
            args.first()
                .and_then(|v| v.as_str())
                .and_then(|s| s.chars().next())
                .map(|c| Value::Int(c as i64))
                .unwrap_or(Value::Null)
        },
        "chr" => |args| {
            args.first()
                .and_then(|v| v.as_i64())
                .and_then(|n| u32::try_from(n).ok())
                .and_then(char::from_u32)
                .map(|c| Value::str(c.to_string()))
                .unwrap_or(Value::Null)
        },
        "instr" | "strpos" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_str()) {
                (Some(haystack), Some(needle)) => {
                    let hay_chars: Vec<char> = haystack.chars().collect();
                    let needle_chars: Vec<char> = needle.chars().collect();

                    if needle_chars.is_empty() {
                        return Value::Int(0);
                    }

                    for i in 0..=hay_chars.len().saturating_sub(needle_chars.len()) {
                        if hay_chars[i..i + needle_chars.len()] == needle_chars[..] {
                            return Value::Int(i as i64 + 1);
                        }
                    }

                    Value::Int(0)
                }
                _ => Value::Null,
            }
        },
        "split_part" => |args| {
            if args.len() < 3 {
                return Value::Null;
            }

            match (args[0].as_str(), args[1].as_str(), args[2].as_i64()) {
                (Some(s), Some(delim), Some(n)) if n > 0 => s
                    .split(delim)
                    .nth((n - 1) as usize)
                    .map(|p| Value::str(p.to_string()))
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            }
        },
        "abs" => |args| num_fn(args, |n| n.abs(), |n| n.abs()),
        "round" => |args| {
            let n = match args.first().and_then(|v| v.as_f64()) {
                Some(n) => n,
                None => return Value::Null,
            };
            let scale = args.get(1).and_then(|v| v.as_i64()).unwrap_or(0);
            let factor = 10f64.powi(scale as i32);
            let result = (n * factor).round() / factor;

            if scale <= 0 {
                Value::Int(result as i64)
            } else {
                Value::Float(result)
            }
        },
        "ceil" | "ceiling" => |args| float_fn(args, |n| n.ceil()),
        "floor" => |args| float_fn(args, |n| n.floor()),
        "trunc" | "truncate" => |args| {
            let n = match args.first().and_then(|v| v.as_f64()) {
                Some(n) => n,
                None => return Value::Null,
            };
            let scale = args.get(1).and_then(|v| v.as_i64()).unwrap_or(0);
            let factor = 10f64.powi(scale as i32);
            let result = (n * factor).trunc() / factor;

            if scale <= 0 {
                Value::Int(result as i64)
            } else {
                Value::Float(result)
            }
        },
        "mod" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            match (&args[0], &args[1]) {
                (Value::Int(a), Value::Int(b)) if *b != 0 => Value::Int(a % b),
                _ => match (args[0].as_f64(), args[1].as_f64()) {
                    (Some(a), Some(b)) if b != 0.0 => Value::Float(a % b),
                    _ => Value::Null,
                },
            }
        },
        "power" | "pow" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            match (args[0].as_f64(), args[1].as_f64()) {
                (Some(a), Some(b)) => Value::Float(a.powf(b)),
                _ => Value::Null,
            }
        },
        "sqrt" => |args| float_fn(args, |n| n.sqrt()),
        "sign" => |args| {
            float_fn(args, |n| {
                if n > 0.0 {
                    1.0
                } else if n < 0.0 {
                    -1.0
                } else {
                    0.0
                }
            })
        },
        "exp" => |args| float_fn(args, |n| n.exp()),
        "ln" => |args| float_fn(args, |n| n.ln()),
        "log10" => |args| float_fn(args, |n| n.log10()),
        "log2" => |args| float_fn(args, |n| n.log2()),
        "log" => |args| {
            let number = |i: usize| args.get(i).and_then(Value::as_f64);
            // `log(x)` is base 10; `log(base, x)` as in PostgreSQL and SQLite.
            match args.len() {
                1 => number(0).map_or(Value::Null, |x| Value::Float(x.log10())),
                _ => match (number(0), number(1)) {
                    (Some(base), Some(x)) => Value::Float(x.log(base)),
                    _ => Value::Null,
                },
            }
        },
        "pi" => |_| Value::Float(std::f64::consts::PI),
        "greatest" => |args| {
            args.iter()
                .filter(|v| !matches!(v, Value::Null))
                .cloned()
                .max_by(|a, b| a.cmp_val(b).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap_or(Value::Null)
        },
        "least" => |args| {
            args.iter()
                .filter(|v| !matches!(v, Value::Null))
                .cloned()
                .min_by(|a, b| a.cmp_val(b).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap_or(Value::Null)
        },
        "coalesce" | "ifnull" => |args| {
            args.iter()
                .find(|v| !matches!(v, Value::Null))
                .cloned()
                .unwrap_or(Value::Null)
        },
        "nullif" => |args| {
            if args.len() < 2 {
                return Value::Null;
            }

            if args[0].sql_eq(&args[1]) {
                Value::Null
            } else {
                args[0].clone()
            }
        },
        "typeof" => |args| {
            Value::str(
                match args.first() {
                    Some(Value::Str(_)) => "text",
                    Some(Value::Int(_)) => "integer",
                    Some(Value::Float(_)) => "float",
                    Some(Value::Bool(_)) => "boolean",
                    Some(Value::Null) | None => "null",
                }
                .to_string(),
            )
        },
        "now" | "current_timestamp" => |_| Value::str(current_datetime_utc(true, true)),
        "current_date" => |_| Value::str(current_datetime_utc(true, false)),
        "current_time" => |_| Value::str(current_datetime_utc(false, true)),
        "date_trunc" => |args| match (
            args.first().and_then(Value::as_str),
            args.get(1).and_then(Value::as_str),
        ) {
            (Some(unit), Some(date)) => eval_date_trunc(unit, date),
            _ => Value::Null,
        },
        "date_diff" => |args| match (
            args.first().and_then(Value::as_str),
            args.get(1).and_then(Value::as_str),
            args.get(2).and_then(Value::as_str),
        ) {
            (Some(unit), Some(d1), Some(d2)) => eval_date_diff(unit, d1, d2),
            _ => Value::Null,
        },
        "date_add" => |args| match (
            args.first().and_then(Value::as_str),
            args.get(1).and_then(Value::as_i64),
            args.get(2).and_then(Value::as_str),
        ) {
            (Some(date), Some(n), Some(unit)) => eval_date_add(date, n, unit),
            (Some(date), Some(n), None) => eval_date_add(date, n, "day"),
            _ => Value::Null,
        },
        "date_sub" => |args| match (
            args.first().and_then(Value::as_str),
            args.get(1).and_then(Value::as_i64),
            args.get(2).and_then(Value::as_str),
        ) {
            (Some(date), Some(n), Some(unit)) => eval_date_add(date, -n, unit),
            (Some(date), Some(n), None) => eval_date_add(date, -n, "day"),
            _ => Value::Null,
        },
        "strftime" => |args| match (
            args.first().and_then(Value::as_str),
            args.get(1).and_then(Value::as_str),
        ) {
            (Some(fmt), Some(date)) => eval_strftime(fmt, date),
            _ => Value::Null,
        },
        "json" => |args| {
            args.first()
                .and_then(parse_json)
                .map_or(Value::Null, |v| Value::str(v.to_string()))
        },
        "json_array" => |args| {
            Value::str(
                serde_json::Value::from(args.iter().map(Value::to_json).collect::<Vec<_>>())
                    .to_string(),
            )
        },
        "json_object" => |args| {
            if !args.len().is_multiple_of(2) {
                return Value::Null;
            }

            let object: serde_json::Map<_, _> = args
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| (pair[0].display(), pair[1].to_json()))
                .collect();
            Value::str(serde_json::Value::Object(object).to_string())
        },
        "json_valid" => |args| match args.first() {
            None | Some(Value::Null) => Value::Null,
            Some(v) => Value::Bool(parse_json(v).is_some()),
        },
        "json_type" => |args| {
            args.first().and_then(parse_json).map_or(Value::Null, |v| {
                Value::str(match v {
                    serde_json::Value::Null => "null",
                    serde_json::Value::Bool(_) => "boolean",
                    serde_json::Value::Number(_) => "number",
                    serde_json::Value::String(_) => "string",
                    serde_json::Value::Array(_) => "array",
                    serde_json::Value::Object(_) => "object",
                })
            })
        },
        "json_array_length" => |args| {
            args.first()
                .and_then(parse_json)
                .and_then(|v| v.as_array().map(|a| Value::Int(a.len() as i64)))
                .unwrap_or(Value::Null)
        },
        "iif" => |args| match args {
            [condition, then, _] if condition.is_truthy() => then.clone(),
            [_, _, other] => other.clone(),
            _ => Value::Null,
        },
        "format" | "printf" => format_value,
        "translate" => |args| match args {
            [Value::Str(s), Value::Str(from), Value::Str(to)] => {
                let to: Vec<char> = to.chars().collect();
                let replaced = s
                    .chars()
                    .filter_map(|c| match from.chars().position(|f| f == c) {
                        Some(i) => to.get(i).copied(),
                        None => Some(c),
                    });
                Value::str(replaced.collect::<String>())
            }
            _ => Value::Null,
        },
        "date" => |args| match args {
            [Value::Str(s)] => eval_date(s),
            _ => Value::Null,
        },
        "unixepoch" => |args| match args {
            [] => eval_unixepoch("now"),
            [Value::Str(s)] => eval_unixepoch(s),
            _ => Value::Null,
        },
        "json_keys" => |args| {
            args.first()
                .and_then(parse_json)
                .and_then(|v| {
                    let keys: Vec<&String> = v.as_object()?.keys().collect();
                    Some(Value::str(serde_json::json!(keys).to_string()))
                })
                .unwrap_or(Value::Null)
        },
        "json_set" => json_set,
        "random" => |_| {
            getrandom::u64().map_or(Value::Null, |n| {
                // The top 53 bits give a uniform float in [0, 1).
                Value::Float((n >> 11) as f64 / (1u64 << 53) as f64)
            })
        },
        "octet_length" => |args| {
            args.first()
                .and_then(Value::as_str)
                .map_or(Value::Null, |s| Value::Int(s.len() as i64))
        },
        "starts_with" => |args| affix_fn(args, |s, a| s.starts_with(a)),
        "ends_with" => |args| affix_fn(args, |s, a| s.ends_with(a)),
        "cbrt" => |args| float_fn(args, f64::cbrt),
        "sin" => |args| float_fn(args, f64::sin),
        "cos" => |args| float_fn(args, f64::cos),
        "tan" => |args| float_fn(args, f64::tan),
        "asin" => |args| float_fn(args, f64::asin),
        "acos" => |args| float_fn(args, f64::acos),
        "atan" => |args| float_fn(args, f64::atan),
        "atan2" => |args| match (
            args.first().and_then(Value::as_f64),
            args.get(1).and_then(Value::as_f64),
        ) {
            (Some(y), Some(x)) => Value::Float(y.atan2(x)),
            _ => Value::Null,
        },
        "degrees" => |args| float_fn(args, f64::to_degrees),
        "radians" => |args| float_fn(args, f64::to_radians),
        _ => return None,
    };

    Some(function)
}

fn vector_metric(args: &[Value], f: fn(&[f64], &[f64]) -> Value) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    let (Some(a), Some(b)) = (parse_vector(&args[0]), parse_vector(&args[1])) else {
        return Value::Null;
    };

    if a.len() != b.len() {
        return Value::Null;
    }

    f(&a, &b)
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn cosine(a: &[f64], b: &[f64]) -> Value {
    let norm = |v: &[f64]| dot(v, v).sqrt();
    let denom = norm(a) * norm(b);

    if denom == 0.0 {
        Value::Null
    } else {
        Value::Float(dot(a, b) / denom)
    }
}

fn l2_distance(a: &[f64], b: &[f64]) -> Value {
    Value::Float(
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).powi(2))
            .sum::<f64>()
            .sqrt(),
    )
}

fn affix_fn(args: &[Value], f: fn(&str, &str) -> bool) -> Value {
    match (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_str),
    ) {
        (Some(s), Some(affix)) => Value::Bool(f(s, affix)),
        _ => Value::Null,
    }
}

const DEFAULT_SNIPPET_CHARS: usize = 100;
/// Bounds the padding a `format` specifier can ask for.
const MAX_FORMAT_WIDTH: usize = 10_000;

/// `%s`, `%d`, `%f`, `%.Nf` and `%%`, with a width and the `-` and `0` flags.
/// Any other specifier, or a missing argument, gives `NULL`.
fn format_value(args: &[Value]) -> Value {
    let Some(format) = args.first().and_then(Value::as_str) else {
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
    }

    Value::str(out)
}

enum PathStep {
    Key(String),
    Index(usize),
}

/// The steps of a path such as `$.a.b[0]`; `None` if malformed.
fn parse_path(path: &str) -> Option<Vec<PathStep>> {
    let path = path.trim().trim_start_matches('$').trim_start_matches('.');
    let mut steps = Vec::new();

    for part in path.split('.').filter(|p| !p.is_empty()) {
        let (key, mut rest) = part.split_at(part.find('[').unwrap_or(part.len()));
        let key = key.trim_matches('"');

        if !key.is_empty() {
            steps.push(PathStep::Key(key.to_string()));
        }

        while let Some(inner) = rest.strip_prefix('[') {
            let (index, tail) = inner.split_once(']')?;
            steps.push(PathStep::Index(index.trim().parse().ok()?));
            rest = tail;
        }

        if !rest.is_empty() {
            return None;
        }
    }

    Some(steps)
}

/// Writes `value` at `steps`, creating missing members. A step that does not fit
/// the value there, or an index past the end of an array, changes nothing.
fn set_path(target: &mut serde_json::Value, steps: &[PathStep], value: serde_json::Value) {
    use serde_json::Value as Json;

    let Some((step, rest)) = steps.split_first() else {
        *target = value;
        return;
    };
    let empty = || match rest.first() {
        None => Some(Json::Null),
        Some(PathStep::Key(_)) => Some(Json::Object(Default::default())),
        Some(PathStep::Index(0)) => Some(Json::Array(Vec::new())),
        Some(PathStep::Index(_)) => None,
    };

    match (step, target) {
        (PathStep::Key(key), Json::Object(map)) => {
            if let Some(child) = map.get_mut(key) {
                set_path(child, rest, value);
            } else if let Some(mut child) = empty() {
                set_path(&mut child, rest, value);
                map.insert(key.clone(), child);
            }
        }
        (PathStep::Index(i), Json::Array(items)) => {
            if let Some(child) = items.get_mut(*i) {
                set_path(child, rest, value);
            } else if *i == items.len()
                && let Some(mut child) = empty()
            {
                set_path(&mut child, rest, value);
                items.push(child);
            }
        }
        _ => {}
    }
}

/// `json_set(json, path, value [, path, value]...)`.
fn json_set(args: &[Value]) -> Value {
    if args.len() < 3 || args.len().is_multiple_of(2) {
        return Value::Null;
    }

    let Some(mut json) = args.first().and_then(parse_json) else {
        return Value::Null;
    };

    for pair in args[1..].as_chunks::<2>().0 {
        let Some(steps) = pair[0].as_str().and_then(parse_path) else {
            return Value::Null;
        };
        set_path(&mut json, &steps, pair[1].to_json());
    }

    Value::str(json.to_string())
}

/// `content` with the tokens of the query wrapped in the markers at `args[markers..]`.
fn mark_matches(args: &[Value], markers: usize, window: Option<usize>) -> Value {
    let (Some(content), Some(query)) = (
        args.first().and_then(Value::as_str),
        args.get(1).and_then(Value::as_str),
    ) else {
        return Value::Null;
    };
    let open = args
        .get(markers)
        .map_or_else(|| "**".to_string(), Value::display);
    let close = args
        .get(markers + 1)
        .map_or_else(|| open.clone(), Value::display);
    let terms = tokenize(query, query_tokenizer());
    let ranges = match_ranges(content, &terms, query_tokenizer());
    let chars: Vec<char> = content.chars().collect();
    let (text, ranges) = match window {
        Some(window) => window_around(&chars, ranges, window),
        None => (content.to_string(), ranges),
    };

    let mut out = String::with_capacity(text.len());
    let mut ranges = ranges.into_iter().peekable();
    let mut inside = None;

    for (i, c) in text.chars().enumerate() {
        if ranges.peek().is_some_and(|&(start, _)| start == i) {
            inside = ranges.next().map(|(_, end)| end);
            out.push_str(&open);
        }

        out.push(c);

        if inside == Some(i + 1) {
            out.push_str(&close);
            inside = None;
        }
    }

    Value::str(out)
}

fn parse_json(v: &Value) -> Option<serde_json::Value> {
    serde_json::from_str(v.as_str()?).ok()
}

fn str_fn(args: &[Value], f: impl Fn(&str) -> String) -> Value {
    args.first()
        .and_then(|v| v.as_str())
        .map(|s| Value::str(f(s)))
        .unwrap_or(Value::Null)
}

fn str_int_fn(args: &[Value], f: impl Fn(&[char], i64) -> String) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (args[0].as_str(), args[1].as_i64()) {
        (Some(s), Some(n)) => {
            let chars: Vec<char> = s.chars().collect();
            Value::str(f(&chars, n))
        }
        _ => Value::Null,
    }
}

fn num_fn(args: &[Value], int_f: impl Fn(i64) -> i64, flt_f: impl Fn(f64) -> f64) -> Value {
    match args.first() {
        Some(Value::Int(n)) => Value::Int(int_f(*n)),
        Some(v) => v
            .as_f64()
            .map(|n| Value::Float(flt_f(n)))
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

fn float_fn(args: &[Value], f: impl Fn(f64) -> f64) -> Value {
    args.first()
        .and_then(|v| v.as_f64())
        .map(|n| Value::Float(f(n)))
        .unwrap_or(Value::Null)
}

/// Builds the set of characters TRIM/LTRIM/RTRIM should strip, defaulting to
/// whitespace when no explicit character argument is given.
fn trim_char_set(args: &[Value], chars_idx: usize) -> Vec<char> {
    args.get(chars_idx)
        .and_then(|v| v.as_str())
        .map(|s| s.chars().collect())
        .unwrap_or_else(|| vec![' ', '\t', '\n', '\r'])
}

fn pad_fn(args: &[Value], left: bool) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    let s = match args[0].as_str() {
        Some(s) => s,
        None => return Value::Null,
    };
    let target_len = match args[1].as_i64() {
        Some(n) => n.max(0) as usize,
        None => return Value::Null,
    };
    let pad_str = args.get(2).and_then(|v| v.as_str()).unwrap_or(" ");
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

/// Distinct programs an engine compiles before it is replaced: each compile
/// grows its token arena.
const MQ_PROGRAM_CAP: usize = 32;

struct MqCache {
    engine: DefaultEngine,
    /// `None` for a program that failed to compile.
    programs: FxHashMap<String, Option<CompiledProgram>>,
}

impl MqCache {
    fn new() -> Self {
        let mut engine = DefaultEngine::default();
        engine.load_builtin_module();
        Self {
            engine,
            programs: FxHashMap::default(),
        }
    }
}

thread_local! {
    static MQ_CACHE: std::cell::RefCell<Option<MqCache>> = const { std::cell::RefCell::new(None) };
}

fn eval_mq_scalar(program: &str, content: &str) -> Value {
    // Unlike `eval`, `eval_compiled` passes the input through for an empty program.
    if program.is_empty() {
        return Value::Null;
    }

    let Ok(input) = parse_markdown_input(content) else {
        return Value::Null;
    };

    MQ_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        if cache.as_ref().is_some_and(|c| {
            c.programs.len() >= MQ_PROGRAM_CAP && !c.programs.contains_key(program)
        }) {
            *cache = None;
        }

        let MqCache { engine, programs } = cache.get_or_insert_with(MqCache::new);

        if !programs.contains_key(program) {
            let compiled = engine.compile(program).ok();
            programs.insert(program.to_string(), compiled);
        }

        let Some(compiled) = &programs[program] else {
            return Value::Null;
        };
        let Ok(output) = engine.eval_compiled(compiled, input.into_iter()) else {
            return Value::Null;
        };
        let parts: Vec<String> = output
            .compact()
            .into_iter()
            .map(|v| v.to_string())
            .collect();

        if parts.is_empty() {
            Value::Null
        } else {
            Value::str(parts.join("\n"))
        }
    })
}

type CachedVector = (String, std::rc::Rc<[f64]>);

thread_local! {
    /// Two most recent parsed vectors, so the query vector isn't re-parsed per row.
    static RECENT_VECTORS: std::cell::RefCell<Vec<CachedVector>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Parses a non-empty JSON array of numbers; `None` for anything else.
fn parse_vector(value: &Value) -> Option<std::rc::Rc<[f64]>> {
    let text = value.as_str()?;
    let hit = RECENT_VECTORS.with(|c| {
        let mut recent = c.borrow_mut();
        let pos = recent.iter().position(|(t, _)| t == text)?;
        recent[..=pos].rotate_right(1);
        Some(recent[0].1.clone())
    });
    if hit.is_some() {
        return hit;
    }

    let parsed: Vec<f64> = serde_json::from_str(text).ok()?;

    if parsed.is_empty() || !parsed.iter().all(|f| f.is_finite()) {
        return None;
    }

    let vector: std::rc::Rc<[f64]> = parsed.into();
    RECENT_VECTORS.with(|c| {
        let mut recent = c.borrow_mut();
        recent.insert(0, (text.to_string(), vector.clone()));
        recent.truncate(2);
    });
    Some(vector)
}

/// Looks up `path` (`key`, `$.a.b`, `a[0].b`) in `json`.
///
/// Scalars map to the matching SQL value; objects and arrays come back as
/// compact JSON text. Invalid JSON or a missing path gives `NULL`.
fn extract_json_path(json: &str, path: &str) -> Value {
    let Ok(mut cur) = serde_json::from_str::<serde_json::Value>(json) else {
        return Value::Null;
    };
    let path = path.trim().trim_start_matches('$').trim_start_matches('.');

    for part in path.split('.').filter(|p| !p.is_empty()) {
        let (key, mut rest) = match part.find('[') {
            Some(i) => (&part[..i], &part[i..]),
            None => (part, ""),
        };
        let key = key.trim_matches('"');

        if !key.is_empty() {
            let Some(next) = cur.get(key) else {
                return Value::Null;
            };
            cur = next.clone();
        }

        while let Some(inner) = rest.strip_prefix('[') {
            let Some((idx, tail)) = inner.split_once(']') else {
                return Value::Null;
            };
            let Some(next) = idx.trim().parse::<usize>().ok().and_then(|i| cur.get(i)) else {
                return Value::Null;
            };
            cur = next.clone();
            rest = tail;
        }

        if !rest.is_empty() {
            return Value::Null;
        }
    }

    json_to_value(cur)
}

fn json_to_value(v: serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => n.as_f64().map_or(Value::Null, Value::Float),
        },
        serde_json::Value::String(s) => Value::str(s),
        other => Value::str(other.to_string()),
    }
}

/// `json -> key` (`as_text = false`, JSON text out) and `json ->> key`
/// (`as_text = true`, typed SQL value out). `key` is an object key or array index.
pub(super) fn json_arrow(json: &Value, key: &Value, as_text: bool) -> Value {
    let Some(parsed) = json
        .as_str()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
    else {
        return Value::Null;
    };
    let found = match key {
        Value::Str(k) => parsed.get(&**k),
        Value::Int(i) => usize::try_from(*i).ok().and_then(|i| parsed.get(i)),
        _ => None,
    };
    match found {
        None => Value::Null,
        Some(v) if as_text => json_to_value(v.clone()),
        Some(v) => Value::str(v.to_string()),
    }
}
