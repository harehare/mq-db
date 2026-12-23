//! Full-text and vector functions.

use crate::indexes::{TokenizerKind, for_each_token, match_ranges, tokenize};
use crate::search::window_around;
use crate::sql::fts::{BM25_CORPUS, query_tokenizer};
use crate::sql::limits::MAX_BUILT_LEN;
use crate::sql::value::Value;

pub(super) fn cosine_similarity(args: &[Value]) -> Value {
    vector_metric(args, cosine)
}

pub(super) fn dot_product(args: &[Value]) -> Value {
    vector_metric(args, |a, b| Value::Float(dot(a, b)))
}

pub(super) fn l2_distance(args: &[Value]) -> Value {
    vector_metric(args, euclidean)
}

type CachedTerms = (String, TokenizerKind, std::rc::Rc<[String]>);

thread_local! {
    /// The last query's terms, so a constant query isn't tokenized per row.
    static RECENT_TERMS: std::cell::RefCell<Option<CachedTerms>> =
        const { std::cell::RefCell::new(None) };
}

fn cached_query_terms(query: &str) -> std::rc::Rc<[String]> {
    let kind = query_tokenizer();

    RECENT_TERMS.with(|c| {
        let mut recent = c.borrow_mut();

        if let Some((q, k, terms)) = recent.as_ref()
            && q == query
            && *k == kind
        {
            return terms.clone();
        }

        let terms: std::rc::Rc<[String]> = tokenize(query, kind).into();
        *recent = Some((query.to_string(), kind, terms.clone()));
        terms
    })
}

pub(super) fn matches(args: &[Value]) -> Value {
    let (Some(content), Some(query)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Bool(false);
    };
    let query_terms = cached_query_terms(&query);

    if query_terms.is_empty() {
        return Value::Bool(false);
    }

    let mut found = vec![false; query_terms.len()];
    for_each_token(&content, query_tokenizer(), |tok| {
        for (hit, q) in found.iter_mut().zip(query_terms.iter()) {
            if q == tok {
                *hit = true;
            }
        }
    });
    Value::Bool(found.iter().all(|&h| h))
}

pub(super) fn score(args: &[Value]) -> Value {
    let (Some(content), Some(query)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Float(0.0);
    };
    let query_terms = cached_query_terms(&query);

    if query_terms.is_empty() {
        return Value::Float(0.0);
    }

    // Term frequency over content length, not BM25: one row has no corpus stats.
    let mut counts = vec![0u32; query_terms.len()];
    let mut total = 0u32;
    for_each_token(&content, query_tokenizer(), |tok| {
        total += 1;

        for (count, q) in counts.iter_mut().zip(query_terms.iter()) {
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
}

pub(super) fn bm25(args: &[Value]) -> Value {
    let (Some(content), Some(query)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Float(0.0);
    };
    let score = BM25_CORPUS.with(|c| {
        c.borrow()
            .as_ref()
            .map(|corpus| corpus.score(&content, &query))
    });
    Value::Float(score.unwrap_or(0.0))
}

pub(super) fn highlight(args: &[Value]) -> Value {
    mark_matches(args, 2, None)
}

pub(super) fn snippet(args: &[Value]) -> Value {
    let window = match args.get(2) {
        None => Some(DEFAULT_SNIPPET_CHARS),
        Some(v) => v.as_i64().and_then(|n| usize::try_from(n).ok()),
    };
    window.map_or(Value::Null, |w| mark_matches(args, 3, Some(w)))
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

pub(super) fn dot(a: &[f64], b: &[f64]) -> f64 {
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

fn euclidean(a: &[f64], b: &[f64]) -> Value {
    Value::Float(
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).powi(2))
            .sum::<f64>()
            .sqrt(),
    )
}

const DEFAULT_SNIPPET_CHARS: usize = 100;

/// `content` with the tokens of the query wrapped in the markers at `args[markers..]`.
fn mark_matches(args: &[Value], markers: usize, window: Option<usize>) -> Value {
    let (Some(content), Some(query)) = (
        args.first().and_then(Value::as_text),
        args.get(1).and_then(Value::as_text),
    ) else {
        return Value::Null;
    };
    let open = args
        .get(markers)
        .map_or_else(|| "**".to_string(), Value::display);
    let close = args
        .get(markers + 1)
        .map_or_else(|| open.clone(), Value::display);
    let terms = tokenize(&query, query_tokenizer());
    let ranges = match_ranges(&content, &terms, query_tokenizer());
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

        if out.len() > MAX_BUILT_LEN {
            return Value::Null;
        }
    }

    Value::str(out)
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
