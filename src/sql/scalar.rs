//! The list of built-in scalar functions; their bodies are in the submodules.

mod datetime;
mod json;
mod misc;
mod mq;
mod numeric;
mod search;
mod string;

use super::value::Value;

pub(super) use json::json_arrow;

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
        "ltrim" => string::ltrim,
        "rtrim" => string::rtrim,
        "concat" => string::concat,
        "concat_ws" => string::concat_ws,
        "replace" => string::replace,
        "regexp_like" => string::regexp_like,
        "regexp_replace" => string::regexp_replace,
        "regexp_extract" => string::regexp_extract,
        "left" => string::left,
        "right" => string::right,
        "lpad" => string::lpad,
        "rpad" => string::rpad,
        "reverse" => string::reverse,
        "repeat" => string::repeat,
        "initcap" => string::initcap,
        "ascii" => string::ascii,
        "chr" => string::chr,
        "instr" | "strpos" => string::instr,
        "split_part" => string::split_part,
        "string_to_array" => string::string_to_array,
        "regexp_count" => string::regexp_count,
        "regexp_extract_all" => string::regexp_extract_all,
        "word_count" => string::word_count,
        "slugify" => string::slugify,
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
        "coalesce" | "ifnull" => misc::coalesce,
        "nullif" => misc::nullif,
        "typeof" => misc::type_of,
        "now" | "current_timestamp" => datetime::now,
        "current_date" => datetime::current_date,
        "current_time" => datetime::current_time,
        "date_trunc" => datetime::date_trunc,
        "date_diff" => datetime::date_diff,
        "date_add" => datetime::date_add,
        "date_sub" => datetime::date_sub,
        "strftime" => datetime::strftime,
        "json" => json::minify,
        "json_array" => json::json_array,
        "json_object" => json::json_object,
        "json_valid" => json::json_valid,
        "json_type" => json::json_type,
        "json_array_length" => json::json_array_length,
        "iif" => misc::iif,
        "format" | "printf" => string::format_value,
        "translate" => string::translate,
        "date" => datetime::date,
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
