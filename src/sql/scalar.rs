//! The list of built-in scalar functions; their bodies are in the submodules.

mod datetime;
mod json;
mod misc;
mod mq;
mod numeric;
mod path;
mod search;
mod string;

use super::value::Value;

pub(super) use json::json_arrow;
pub(super) use numeric::round_to_scale;

/// A scalar function over its evaluated arguments.
pub(super) type ScalarFn = fn(&[Value]) -> Value;

/// The implementation of the function `name` (lowercase). This is the only list
/// of scalar functions: a name is supported exactly when it has an arm here.
pub(super) fn scalar_function(name: &str) -> Option<ScalarFn> {
    let function: ScalarFn = match name {
        "under" => misc::under,
        "json_extract" => json::json_extract,
        "cosine_similarity" => search::cosine_similarity,
        "dot_product" => search::dot_product,
        "l2_distance" => search::l2_distance,
        "mq" => mq::mq,
        "match" => search::matches,
        "score" => search::score,
        "bm25" => search::bm25,
        "highlight" => search::highlight,
        "snippet" => search::snippet,
        "lower" => string::lower,
        "upper" => string::upper,
        "length" | "len" | "char_length" | "character_length" => string::length,
        "trim" => string::trim,
        "btrim" => string::btrim,
        "ltrim" => string::ltrim,
        "rtrim" => string::rtrim,
        "concat" => string::concat,
        "concat_ws" => string::concat_ws,
        "replace" => string::replace,
        "regexp_like" => string::regexp_like,
        "regexp_replace" => string::regexp_replace,
        "regexp_extract" | "regexp_substr" => string::regexp_extract,
        "left" => string::left,
        "right" => string::right,
        "lpad" => string::lpad,
        "rpad" => string::rpad,
        "reverse" => string::reverse,
        "repeat" => string::repeat,
        "initcap" => string::initcap,
        "ascii" | "unicode" => string::ascii,
        "chr" => string::chr,
        "instr" | "strpos" => string::instr,
        "split_part" => string::split_part,
        "string_to_array" => string::string_to_array,
        "regexp_count" => string::regexp_count,
        "regexp_extract_all" => string::regexp_extract_all,
        "word_count" => string::word_count,
        "contains" => string::contains,
        "levenshtein" => string::levenshtein,
        "sha256" => string::sha256,
        "md5" => string::md5,
        "hex" => string::hex_text,
        "unhex" => string::unhex,
        "json_patch" => json::json_patch,
        "julianday" => datetime::julianday,
        "regexp_split_to_array" => string::regexp_split_to_array,
        "array_to_string" => json::array_to_string,
        "array_contains" => json::array_contains,
        "array_distinct" => json::array_distinct,
        "array_sort" => json::array_sort,
        "array_overlaps" => json::array_overlaps,
        "array_position" => json::array_position,
        "array_append" => json::array_append,
        "array_slice" => json::array_slice,
        "json_remove" => json::json_remove,
        "slugify" => string::slugify,
        "basename" => path::basename,
        "dirname" => path::dirname,
        "url_encode" => path::url_encode,
        "url_decode" => path::url_decode,
        "abs" => numeric::abs,
        "round" => numeric::round,
        "ceil" | "ceiling" => numeric::ceil,
        "floor" => numeric::floor,
        "trunc" | "truncate" => numeric::trunc,
        "mod" => numeric::modulo,
        "power" | "pow" => numeric::power,
        "sqrt" => numeric::sqrt,
        "sign" => numeric::sign,
        "exp" => numeric::exp,
        "ln" => numeric::ln,
        "log10" => numeric::log10,
        "log2" => numeric::log2,
        "log" => numeric::log,
        "pi" => numeric::pi,
        "greatest" => numeric::greatest,
        "least" => numeric::least,
        "coalesce" | "ifnull" | "nvl" => misc::coalesce,
        "nullif" => misc::nullif,
        "typeof" => misc::type_of,
        "now" | "current_timestamp" => datetime::now,
        "current_date" => datetime::current_date,
        "current_time" => datetime::current_time,
        "date_trunc" => datetime::date_trunc,
        "date_diff" | "datediff" => datetime::date_diff,
        "date_add" => datetime::date_add,
        "date_sub" => datetime::date_sub,
        "strftime" => datetime::strftime,
        "to_char" => datetime::to_char,
        "make_date" => datetime::make_date,
        "json" => json::minify,
        "json_array" => json::json_array,
        "json_object" => json::json_object,
        "json_valid" => json::json_valid,
        "json_type" => json::json_type,
        "json_array_length" | "array_length" => json::json_array_length,
        "iif" | "if" => misc::iif,
        "format" | "printf" => string::format_value,
        "translate" => string::translate,
        "date" => datetime::date,
        "datetime" => datetime::datetime,
        "date_part" => datetime::date_part,
        "year" => datetime::year,
        "quarter" => datetime::quarter,
        "month" => datetime::month,
        "day" => datetime::day,
        "hour" => datetime::hour,
        "minute" => datetime::minute,
        "second" => datetime::second,
        "dayname" => datetime::dayname,
        "monthname" => datetime::monthname,
        "last_day" => datetime::last_day,
        "from_unixtime" | "to_timestamp" => datetime::from_unixtime,
        "unixepoch" => datetime::unixepoch,
        "json_keys" => json::json_keys,
        "json_set" => json::json_set,
        "random" => numeric::random,
        "octet_length" => string::octet_length,
        "starts_with" => string::starts_with,
        "ends_with" => string::ends_with,
        "cbrt" => numeric::cbrt,
        "sin" => numeric::sin,
        "cos" => numeric::cos,
        "tan" => numeric::tan,
        "asin" => numeric::asin,
        "acos" => numeric::acos,
        "atan" => numeric::atan,
        "atan2" => numeric::atan2,
        "degrees" => numeric::degrees,
        "radians" => numeric::radians,
        _ => return None,
    };

    Some(function)
}

/// The fewest and most arguments of the function `name` (lowercase).
pub(super) fn arity(name: &str) -> (usize, usize) {
    const ANY: usize = usize::MAX;

    match name {
        "pi" | "random" | "now" => (0, 0),
        // The clock functions take a precision, which is ignored.
        "current_date" | "current_time" | "current_timestamp" | "unixepoch" | "julianday" => (0, 1),
        "json_array" | "json_object" => (0, ANY),
        "trim" | "btrim" | "ltrim" | "rtrim" | "round" | "trunc" | "truncate" | "ceil"
        | "ceiling" | "floor" | "log" | "basename" => (1, 2),
        "concat" | "concat_ws" | "greatest" | "least" | "coalesce" | "ifnull" | "format"
        | "printf" => (1, ANY),
        "json_extract"
        | "json_patch"
        | "cosine_similarity"
        | "dot_product"
        | "l2_distance"
        | "mq"
        | "match"
        | "score"
        | "bm25"
        | "regexp_like"
        | "regexp_count"
        | "regexp_split_to_array"
        | "left"
        | "right"
        | "repeat"
        | "instr"
        | "strpos"
        | "string_to_array"
        | "contains"
        | "starts_with"
        | "ends_with"
        | "levenshtein"
        | "array_to_string"
        | "array_contains"
        | "array_overlaps"
        | "array_position"
        | "array_append"
        | "regexp_substr"
        | "to_char"
        | "mod"
        | "power"
        | "pow"
        | "atan2"
        | "nullif"
        | "date_trunc"
        | "date_part"
        | "strftime"
        | "nvl" => (2, 2),
        "regexp_extract" | "regexp_extract_all" | "lpad" | "rpad" | "date_add" | "date_sub" => {
            (2, 3)
        }
        "highlight" => (2, 4),
        "snippet" => (2, 5),
        "json_remove" => (2, ANY),
        "replace" | "translate" | "split_part" | "date_diff" | "datediff" | "iif" | "if"
        | "array_slice" | "make_date" => (3, 3),
        "regexp_replace" => (3, 4),
        "json_set" => (3, ANY),
        "under" => (4, 4),
        _ => (1, 1),
    }
}
