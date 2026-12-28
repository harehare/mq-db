//! JSON functions and the `->` operators.

use crate::sql::limits::{MAX_BUILT_LEN, join_within_limit};
use crate::sql::value::Value;
use rustc_hash::FxHashSet;

pub(super) fn json_extract(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    let json = args[0].as_text().unwrap_or_default();
    let path = args[1].as_text().unwrap_or_default();
    extract_json_path(&json, &path)
}

pub(super) fn minify(args: &[Value]) -> Value {
    args.first()
        .and_then(parse_json)
        .map_or(Value::Null, |v| Value::str(v.to_string()))
}

pub(super) fn json_array(args: &[Value]) -> Value {
    if too_long_to_build(args) {
        return Value::Null;
    }

    built(serde_json::Value::from(
        args.iter().map(Value::to_json).collect::<Vec<_>>(),
    ))
}

pub(super) fn json_object(args: &[Value]) -> Value {
    if !args.len().is_multiple_of(2) || too_long_to_build(args) {
        return Value::Null;
    }

    let object: serde_json::Map<_, _> = args
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0].display(), pair[1].to_json()))
        .collect();
    built(serde_json::Value::Object(object))
}

/// Whether the arguments of a JSON function already exceed the limit together.
fn too_long_to_build(args: &[Value]) -> bool {
    let len: usize = args.iter().filter_map(Value::as_str).map(str::len).sum();
    len > MAX_BUILT_LEN
}

fn built(json: serde_json::Value) -> Value {
    let text = json.to_string();

    if text.len() > MAX_BUILT_LEN {
        return Value::Null;
    }

    Value::str(text)
}

pub(super) fn json_valid(args: &[Value]) -> Value {
    match args.first() {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::Bool(parse_json(v).is_some()),
    }
}

pub(super) fn json_type(args: &[Value]) -> Value {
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
}

pub(super) fn json_array_length(args: &[Value]) -> Value {
    args.first()
        .and_then(parse_json)
        .and_then(|v| v.as_array().map(|a| Value::Int(a.len() as i64)))
        .unwrap_or(Value::Null)
}

pub(super) fn json_keys(args: &[Value]) -> Value {
    args.first()
        .and_then(parse_json)
        .and_then(|v| {
            let keys: Vec<&String> = v.as_object()?.keys().collect();
            Some(Value::str(serde_json::json!(keys).to_string()))
        })
        .unwrap_or(Value::Null)
}

enum PathStep {
    Key(String),
    Index(usize),
}

/// The steps of a path such as `$.a."b.c"[0]`; `None` if malformed or
/// unsupported.
fn parse_path(path: &str) -> Option<Vec<PathStep>> {
    let path = path.trim();
    let path = path.strip_prefix('$').unwrap_or(path);
    let mut rest = path.strip_prefix('.').unwrap_or(path);
    let mut steps = Vec::new();
    // Whether a key must come next, as after a `.`.
    let mut need_key = rest.len() < path.len();

    while !rest.is_empty() {
        if let Some(inner) = rest.strip_prefix('[') {
            if need_key && !steps.is_empty() {
                return None;
            }

            let (index, tail) = inner.split_once(']')?;
            steps.push(PathStep::Index(index.trim().parse().ok()?));
            rest = tail;
        } else if let Some(inner) = rest.strip_prefix('"') {
            let (key, tail) = inner.split_once('"')?;

            // Escapes are not supported.
            if key.contains('\\') {
                return None;
            }

            steps.push(PathStep::Key(key.to_string()));
            rest = tail;
        } else {
            let (key, tail) = rest.split_at(rest.find(['.', '[']).unwrap_or(rest.len()));

            if key.is_empty() {
                return None;
            }

            steps.push(PathStep::Key(key.to_string()));
            rest = tail;
        }

        need_key = false;

        if let Some(tail) = rest.strip_prefix('.') {
            if tail.is_empty() || tail.starts_with('[') {
                return None;
            }

            rest = tail;
            need_key = true;
        } else if !rest.is_empty() && !rest.starts_with('[') {
            return None;
        }
    }

    Some(steps)
}

/// Writes `value` at `steps`, creating missing members, and returns whether it
/// did. A step that does not fit the value there, or an index past the end of an
/// array, changes nothing.
fn set_path(target: &mut serde_json::Value, steps: &[PathStep], value: serde_json::Value) -> bool {
    use serde_json::Value as Json;

    let Some((step, rest)) = steps.split_first() else {
        *target = value;
        return true;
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
                return set_path(child, rest, value);
            }
            if let Some(mut child) = empty()
                && set_path(&mut child, rest, value)
            {
                map.insert(key.clone(), child);
                return true;
            }
        }
        (PathStep::Index(i), Json::Array(items)) => {
            if let Some(child) = items.get_mut(*i) {
                return set_path(child, rest, value);
            }
            if *i == items.len()
                && let Some(mut child) = empty()
                && set_path(&mut child, rest, value)
            {
                items.push(child);
                return true;
            }
        }
        _ => {}
    }

    false
}

/// `json_set(json, path, value [, path, value]...)`.
pub(super) fn json_set(args: &[Value]) -> Value {
    if args.len() < 3 || args.len().is_multiple_of(2) || too_long_to_build(args) {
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

    built(json)
}

/// Applies `patch` to `target` as a JSON merge patch (RFC 7386).
fn merge_patch(target: &mut serde_json::Value, patch: serde_json::Value) {
    let serde_json::Value::Object(patch) = patch else {
        *target = patch;
        return;
    };

    if !target.is_object() {
        *target = serde_json::Value::Object(Default::default());
    }

    if let serde_json::Value::Object(target) = target {
        for (key, value) in patch {
            if value.is_null() {
                target.remove(&key);
            } else {
                merge_patch(target.entry(key).or_insert(serde_json::Value::Null), value);
            }
        }
    }
}

/// `json_patch(target, patch)`; `NULL` if either is not JSON.
pub(super) fn json_patch(args: &[Value]) -> Value {
    let (Some(mut target), Some(patch)) = (
        args.first().and_then(parse_json),
        args.get(1).and_then(parse_json),
    ) else {
        return Value::Null;
    };
    merge_patch(&mut target, patch);
    Value::str(target.to_string())
}

/// `json_remove(json, path [, path]...)`; a missing path changes nothing.
pub(super) fn json_remove(args: &[Value]) -> Value {
    let Some((json, paths)) = args.split_first() else {
        return Value::Null;
    };
    let Some(mut json) = parse_json(json) else {
        return Value::Null;
    };

    for path in paths {
        let Some(steps) = path.as_str().and_then(parse_path) else {
            return Value::Null;
        };
        let Some((last, parents)) = steps.split_last() else {
            return Value::Null;
        };
        let parent = parents.iter().try_fold(&mut json, |at, step| match step {
            PathStep::Key(key) => at.get_mut(key),
            PathStep::Index(i) => at.get_mut(*i),
        });

        match (parent, last) {
            (Some(serde_json::Value::Object(map)), PathStep::Key(key)) => {
                map.remove(key);
            }
            (Some(serde_json::Value::Array(items)), PathStep::Index(i)) if *i < items.len() => {
                items.remove(*i);
            }
            _ => {}
        }
    }

    built(json)
}

/// Whether an element of a JSON array equals the value; `NULL` for no array.
pub(super) fn array_contains(args: &[Value]) -> Value {
    let [array, wanted] = args else {
        return Value::Null;
    };

    match parse_json(array) {
        Some(serde_json::Value::Array(items)) if !wanted.is_null() => Value::Bool(
            items
                .into_iter()
                .any(|item| json_to_value(item).sql_eq(wanted)),
        ),
        _ => Value::Null,
    }
}

fn parse_array(v: &Value) -> Option<Vec<serde_json::Value>> {
    match parse_json(v)? {
        serde_json::Value::Array(items) => Some(items),
        _ => None,
    }
}

/// A JSON array without repeated elements, keeping the first of each.
pub(super) fn array_distinct(args: &[Value]) -> Value {
    let Some(mut items) = args.first().and_then(parse_array) else {
        return Value::Null;
    };
    let mut seen = FxHashSet::default();
    items.retain(|item| seen.insert(item.to_string()));
    built(items.into())
}

/// A JSON array in the order `ORDER BY` gives its elements.
pub(super) fn array_sort(args: &[Value]) -> Value {
    let Some(items) = args.first().and_then(parse_array) else {
        return Value::Null;
    };
    let mut keyed: Vec<_> = items
        .into_iter()
        .map(|item| (json_to_value(item.clone()), item))
        .collect();
    keyed.sort_by(|(a, _), (b, _)| a.sort_cmp(b));
    built(keyed.into_iter().map(|(_, item)| item).collect())
}

/// Whether two JSON arrays share an element other than `null`.
pub(super) fn array_overlaps(args: &[Value]) -> Value {
    let [a, b] = args else {
        return Value::Null;
    };
    let (Some(a), Some(b)) = (parse_array(a), parse_array(b)) else {
        return Value::Null;
    };
    let texts: FxHashSet<String> = a
        .iter()
        .filter(|item| !item.is_null())
        .map(ToString::to_string)
        .collect();
    Value::Bool(b.iter().any(|item| texts.contains(&item.to_string())))
}

/// The place of the first element equal to the value, from 1; `NULL` if none is.
pub(super) fn array_position(args: &[Value]) -> Value {
    let [array, wanted] = args else {
        return Value::Null;
    };
    let is_wanted = |item| match json_to_value(item) {
        Value::Null => wanted.is_null(),
        item => item.sql_eq(wanted),
    };

    parse_array(array)
        .and_then(|items| items.into_iter().position(is_wanted))
        .map_or(Value::Null, |at| Value::Int(at as i64 + 1))
}

/// A JSON array with one more element at its end.
pub(super) fn array_append(args: &[Value]) -> Value {
    let [array, item] = args else {
        return Value::Null;
    };
    let Some(mut items) = parse_array(array) else {
        return Value::Null;
    };
    items.push(item.to_json());
    built(items.into())
}

/// The elements from one place to another, both included. Places count from 1,
/// or from -1 at the end.
pub(super) fn array_slice(args: &[Value]) -> Value {
    let [array, Value::Int(first), Value::Int(last)] = args else {
        return Value::Null;
    };
    let Some(items) = parse_array(array) else {
        return Value::Null;
    };
    let len = items.len() as i64;
    let place = |n: i64| if n < 0 { n.saturating_add(len + 1) } else { n };
    let skipped = place(*first).clamp(1, len + 1) - 1;
    let taken = place(*last).clamp(skipped, len) - skipped;

    built(
        items
            .into_iter()
            .skip(skipped as usize)
            .take(taken as usize)
            .collect(),
    )
}

/// The elements of a JSON array joined by a separator, skipping `null`s.
pub(super) fn array_to_string(args: &[Value]) -> Value {
    let [array, sep] = args else {
        return Value::Null;
    };

    match (parse_json(array), sep.as_text()) {
        (Some(serde_json::Value::Array(items)), Some(sep)) => {
            let parts = items
                .into_iter()
                .map(json_to_value)
                .filter(|v| !v.is_null())
                .map(|v| v.display());
            join_within_limit(parts, &sep).map_or(Value::Null, Value::str)
        }
        _ => Value::Null,
    }
}

fn parse_json(v: &Value) -> Option<serde_json::Value> {
    serde_json::from_str(&v.as_text()?).ok()
}

/// Looks up `path` (`key`, `$.a.b`, `a[0].b`) in `json`.
///
/// Scalars map to the matching SQL value; objects and arrays come back as
/// compact JSON text. Invalid JSON or a missing path gives `NULL`.
fn extract_json_path(json: &str, path: &str) -> Value {
    let Ok(mut cur) = serde_json::from_str::<serde_json::Value>(json) else {
        return Value::Null;
    };
    let Some(steps) = parse_path(path) else {
        return Value::Null;
    };

    for step in steps {
        let next = match &step {
            PathStep::Key(key) => cur.get(key),
            PathStep::Index(i) => cur.get(i),
        };
        let Some(next) = next else {
            return Value::Null;
        };
        cur = next.clone();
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
pub(in crate::sql) fn json_arrow(json: &Value, key: &Value, as_text: bool) -> Value {
    let Some(parsed) = json
        .as_text()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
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
