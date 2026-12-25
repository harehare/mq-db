//! Functions over file paths and URLs, such as `documents.path` and `links.url`.

use crate::sql::limits::MAX_BUILT_LEN;
use crate::sql::links::percent_decode;
use crate::sql::value::Value;
use std::path::Path;

/// `basename(path [, suffix])`: the last component, without `suffix` if it ends so.
pub(super) fn basename(args: &[Value]) -> Value {
    let Some(path) = args.first().and_then(Value::as_text) else {
        return Value::Null;
    };
    let name = Path::new(&*path)
        .file_name()
        .map_or("".into(), |name| name.to_string_lossy());

    match args.get(1).map(Value::as_text) {
        None => Value::str(name),
        Some(None) => Value::Null,
        Some(Some(suffix)) => Value::str(match name.strip_suffix(&*suffix) {
            Some(stem) if !stem.is_empty() => stem,
            _ => &name,
        }),
    }
}

/// The path without its last component; `.` if there is only one.
pub(super) fn dirname(args: &[Value]) -> Value {
    let Some(path) = args.first().and_then(Value::as_text) else {
        return Value::Null;
    };
    let path = Path::new(&*path);

    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Value::str("."),
        Some(parent) => Value::str(parent.to_string_lossy()),
        None if path.has_root() => Value::str(path.to_string_lossy()),
        None => Value::str("."),
    }
}

/// Percent-encodes everything but the characters RFC 3986 leaves unreserved.
pub(super) fn url_encode(args: &[Value]) -> Value {
    let Some(text) = args.first().and_then(Value::as_text) else {
        return Value::Null;
    };

    if text.len() > MAX_BUILT_LEN / 3 {
        return Value::Null;
    }

    let mut out = String::with_capacity(text.len());

    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }

    Value::str(out)
}

/// Decodes `%XX`; anything else, `+` included, stays as it is.
pub(super) fn url_decode(args: &[Value]) -> Value {
    args.first()
        .and_then(Value::as_text)
        .map_or(Value::Null, |s| Value::str(percent_decode(&s)))
}
