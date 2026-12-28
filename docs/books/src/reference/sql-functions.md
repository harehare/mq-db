# Built-in Functions

## mq-db-specific

| Function | Description |
| --- | --- |
| `under(pre, post, anc_pre, anc_post)` | `O(1)` interval ancestor check, see [Index Layers](index-layers.md) |
| `mq(program, content)` | Run an mq program against Markdown content |
| `json_extract(json, path)` | Extract a value from a JSON string. `path` is a key, a dotted path or an index: `owner`, `$.a.b`, `tags[0]`. Scalars keep their type, objects and arrays come back as JSON text, and a missing path or invalid JSON gives `NULL` |
| `json -> key`, `json ->> key` | `key` is an object key or array index. `->` returns JSON text (strings stay quoted); `->>` returns a typed value like `json_extract`. Chainable: `properties->'a'->>'b'`. Missing key or invalid JSON gives `NULL` |
| `CAST(x AS type)` | `INTEGER`, `FLOAT`, `DECIMAL(p, s)` (rounded to `s` places, halves away from zero; `NULL` past `p` digits), `TEXT`, `BOOLEAN`, `DATE` and `TIMESTAMP(p)` (up to `p` fraction digits, all without `p`); `NULL` when the value cannot convert. Other types pass the value through |
| `cosine_similarity(a, b)` | Cosine similarity of two vectors given as JSON arrays of numbers, e.g. `'[0.1,0.2]'`. `NULL` for invalid JSON, non-numbers, an empty array, mismatched lengths or a zero vector |
| `dot_product(a, b)` | Dot product, same input rules |
| `l2_distance(a, b)` | Euclidean distance, same input rules |
| `match(content, query)` | Full-text search: true iff every tokenized term in `query` appears in `content`; index-accelerated when `content` is a bare column reference and `query` is a string literal. See [Full-Text Search](full-text-search.md) |
| `highlight(content, query[, open[, close]])` | `content` with the query's terms wrapped in `open` / `close` (default `**`) |
| `snippet(content, query[, max_chars[, open[, close]]])` | Like `highlight`, cut to about `max_chars` (default 100) around the first match |
| `score(content, query)` | Simple term-frequency relevance score for `query` against `content` (no IDF, see [Storage Format](storage-format.md)) |
| `bm25(content, query)` | Okapi BM25 relevance score, IDF-weighted across the whole store (`k1=1.2`, `b=0.75`) |

```sql
-- Hierarchy query: everything nested under a heading
SELECT b.block_type, b.content
FROM blocks b
WHERE b.document_id = (SELECT document_id FROM blocks WHERE block_type = 'heading' AND content = 'Architecture')
  AND under(b.pre, b.post,
    (SELECT pre  FROM blocks WHERE block_type = 'heading' AND content = 'Architecture'),
    (SELECT post FROM blocks WHERE block_type = 'heading' AND content = 'Architecture'));

-- Run an mq program inline against block content
SELECT mq('.h1 | to_text', content) AS title
FROM blocks WHERE block_type = 'code' AND lang = 'markdown';
```

## JSON

| Function | Description |
| --- | --- |
| `json` | Validate and minify JSON text; `NULL` if invalid |
| `json_array(a, …)` / `json_object(key, value, …)` | Build JSON text. A string argument stays a string, even if it looks like JSON |
| `ARRAY[a, …]` | The same as `json_array(a, …)`. Arrays cannot be nested |
| `json_valid` | Whether the text is JSON |
| `json_type` | `object`, `array`, `string`, `number`, `boolean` or `null` |
| `json_array_length` / `array_length` | Number of elements of a JSON array |
| `json_keys(json)` | The keys of an object as a JSON array; `NULL` for anything else |
| `json_set(json, path, value, …)` | A copy with `value` at `path` (`$.a.b[0]`), creating missing members. A path that does not fit, or an index past the end of an array, changes nothing |
| `json_remove(json, path, …)` | A copy without the members at the paths; a missing path changes nothing |
| `json_patch(json, patch)` | A JSON merge patch ([RFC 7386](https://www.rfc-editor.org/rfc/rfc7386)): members of `patch` replace those of `json`, and a `null` removes one |
| `array_contains(json, value)` | Whether an element of a JSON array equals `value`, such as a front matter tag: `array_contains(properties->'tags', 'rust')` |
| `array_overlaps(a, b)` | Whether two JSON arrays share an element other than `null`: `array_overlaps(tags, '["api", "ops"]')` |
| `array_distinct(json)` | A JSON array without repeated elements, keeping the first of each |
| `array_sort(json)` | A JSON array in `ORDER BY` order: `null`, booleans, numbers, then text |
| `array_position(json, value)` | The place of the first element equal to `value`, counting from 1; `NULL` if none is |
| `array_append(json, value)` | A JSON array with `value` added at the end |
| `array_slice(json, first, last)` | The elements from one place to another, both included; places count from 1, or from -1 at the end |
| `array_to_string(json, sep)` | The elements of a JSON array joined by `sep`, without `null`s |
| `json_each(json)` | Table function: one `key`, `value`, `type` row per member of an object or array, see [`json_each`](select.md#json_each) |

## String

| Function | Description |
| --- | --- |
| `lower` / `upper` | Case conversion |
| `length` / `len` / `char_length` / `character_length` | Character count |
| `trim` (`btrim`) / `ltrim` / `rtrim` | Strip whitespace, or the given characters |
| `concat` / `concat_ws` | Join strings (with optional separator), skipping `NULL`s; `\|\|` with a `NULL` is `NULL` |
| `replace` | Replace all occurrences of a substring |
| `substring` / `substr` | Extract a substring (1-based, `FROM`/`FOR` or comma form) |
| `position` / `instr` / `strpos` | Find the 1-based index of a substring (`0` if absent) |
| `left` / `right` | First/last `n` characters |
| `lpad` / `rpad` | Pad to a fixed length (`NULL` above 10,000,000) |
| `reverse` | Reverse a string |
| `repeat` | Repeat a string `n` times (`NULL` if the result would exceed 10,000,000 bytes) |
| `initcap` | Capitalize each word |
| `ascii` (`unicode`) / `chr` | Char ↔ code point |
| `split_part` | Extract the nth delimiter-separated field |
| `string_to_array(s, delim)` | Split into a JSON array; expand it with `UNNEST` |
| `regexp_substr(s, pattern)` | The first match; `NULL` if there is none |
| `regexp_count(s, pattern)` | Number of matches |
| `regexp_extract_all(s, pattern[, group])` | Every match, or its capture group, as a JSON array |
| `word_count(s)` | Words separated by spaces, plus each CJK character; punctuation on its own is not counted |
| `slugify(s)` | The GitHub-style `#fragment` of a heading, as link resolution reads it |
| `regexp_split_to_array(s, pattern)` | The text between the matches, as a JSON array |
| `starts_with` / `ends_with` / `contains` | Whether a string begins / ends with / contains another; case-sensitive, unlike `LIKE` |
| `levenshtein(a, b)` | Edit distance, for finding near-duplicates and typos; `NULL` above 10,000 characters |
| `sha256(s)` / `md5(s)` | SHA-256 or MD5 in hexadecimal; MD5 is for comparing, not for security |
| `hex(s)` / `unhex(h)` | The bytes of the text in uppercase hexadecimal, and back; `unhex` is `NULL` unless the digits spell UTF-8 text |
| `octet_length` | Length in bytes |
| `overlay(s PLACING new FROM n [FOR len])` | Replace `len` characters from the `n`th; as many as `new` has by default |
| `regexp_replace(s, pattern, new[, flags])` | Replace every match; `$1` is a capture group and the flag `i` ignores case |
| `translate(s, from, to)` | Replace each character of `from` with the one at its place in `to`; characters with none are removed |
| `format` / `printf` | `%s`, `%d`, `%f`, `%.2f` and `%%`, with a width and the `-` / `0` flags; other specifiers give `NULL` |

### Paths and URLs

| Function | Description |
| --- | --- |
| `basename(path[, suffix])` | The last component of a path, without `suffix` if it ends with it: `basename(path, '.md')` |
| `dirname(path)` | The path without its last component; `.` if there is only one |
| `url_encode(s)` | Percent-encode everything but letters, digits, `-`, `.`, `_` and `~` |
| `url_decode(s)` | Decode `%XX`, such as in `links.url`; `+` stays as it is |

```sql
-- Documents and blocks per directory
SELECT dirname(path) AS dir, count(*) AS documents, sum(block_count) AS blocks
FROM documents GROUP BY dirname(path) ORDER BY dir;
```

### Pattern matching

| Operator | Description |
| --- | --- |
| `LIKE` / `ILIKE` | `%` is any text and `_` any character; both ignore case |
| `REGEXP` / `RLIKE` / `~` / `!~` | Regular expression found in the text, or not |
| `~*` / `!~*` | The same, ignoring case |
| `SIMILAR TO` | A pattern for the whole text: `%` and `_`, plus `\|`, `*`, `+`, `?`, `{}`, `()` and `[]` |

A function called with the wrong number of arguments is an error.

## Numeric

| Function | Description |
| --- | --- |
| `abs` | Absolute value |
| `round` / `trunc` / `truncate` | Round / truncate, with optional decimal scale |
| `ceil` / `ceiling` / `floor` | Round up / down |
| `mod` | Remainder |
| `power` / `pow` / `sqrt` | Exponentiation / square root |
| `exp` / `ln` | `e^x` / natural log |
| `log(x)` / `log(base, x)` / `log10` / `log2` | Logarithm; `log(x)` is base 10 |
| `sign` | `-1` / `0` / `1` |
| `pi` | π |
| `cbrt` | Cube root |
| `sin` / `cos` / `tan` / `asin` / `acos` / `atan` / `atan2` | Trigonometry, in radians |
| `degrees` / `radians` | Angle conversion |
| `random` | Float in `[0, 1)` |
| `greatest` / `least` | Max / min across arguments (ignoring `NULL`) |

A string built by `concat`, `concat_ws`, `replace`, `regexp_replace`, `repeat`, `format`, `highlight`, `snippet`, the JSON functions or `||` is `NULL` if it would exceed 10,000,000 bytes. In an `UPDATE`, that writes `NULL`.

`&`, `|`, `~`, `<<` and `>>` work on the bits of integers. Mixing `&`, `|` and shifts needs parentheses, as databases disagree on their order: `(flags | 1) & 3`.

Integer `+`, `-`, `*` and `/` give a float when the result does not fit in an integer.

## Date/Time

| Function | Description |
| --- | --- |
| `now` / `current_timestamp` | Current UTC date and time |
| `current_date` | Current UTC date |
| `current_time` | Current UTC time |
| `date(s)` | The date of a date or date-time string; `date('now')` is today |
| `datetime(s)` | The date and time of a date or date-time string |
| `date_trunc(unit, s)` | Start of the `year`, `quarter`, `month`, `week` (Monday), `day`, `hour`, `minute` or `second` |
| `date_diff(unit, from, to)` / `datediff` | Number of unit boundaries between two dates; same units |
| `date_add(s, n[, unit])` / `date_sub` | Move a date by `n` units (default `day`); same units |
| `last_day(s)` | The last day of the month of a date |
| `generate_series(start, stop[, unit])` | Table function: one row per date, see [`generate_series`](select.md#generate_series) |
| `year` / `quarter` / `month` / `day` / `hour` / `minute` / `second(s)` | That part of a date or timestamp as a number |
| `dayname(s)` / `monthname(s)` | The English name of the weekday or month |
| `EXTRACT(field FROM s)` / `date_part('field', s)` | `year`, `quarter`, `month`, `week` (ISO), `day`, `hour`, `minute`, `second`, `dow`, `isodow`, `isoyear`, `doy` or `epoch` |
| `strftime(format, s)` | `%Y %y %m %B %b %d %e %H %I %M %S %p %j %w %u %A %a %V %G %F %T %s %%` |
| `to_char(s, format)` | PostgreSQL patterns: `YYYY YY IYYY MM MON MONTH DD DDD DY DAY ID IW HH24 HH12 HH MI SS AM PM`. Letters are matched in any case, and names follow it. `FM` before a pattern drops its padding. Put other letters in double quotes: `to_char(s, 'YYYY-MM-DD"T"HH24:MI')`; otherwise the result is `NULL` |
| `make_date(year, month, day)` | A date; `NULL` if there is no such day |
| `from_unixtime(n)` / `to_timestamp(n)` | The UTC date and time `n` seconds after 1970-01-01 |
| `unixepoch()` / `unixepoch(s)` | Seconds since 1970-01-01; the string is read as UTC, ignoring any offset |
| `julianday()` / `julianday(s)` | The Julian day number, with the time of day as its fraction. Unlike `unixepoch`, it counts fractions of a second and converts an offset such as `+09:00` to UTC |

### `INTERVAL`

Add an `INTERVAL` to a date or date-time string, or subtract one:

```sql
-- Documents whose front matter `date` is more than 30 days old
SELECT path FROM documents
WHERE properties->>'date' < current_date - INTERVAL '30 days'
```

Write `INTERVAL '1 year 2 months'`, `INTERVAL '30' DAY` or `INTERVAL 30 DAY`, with years, months, weeks, days, hours, minutes and seconds in whole numbers. Adding months keeps the day where it can (`2026-01-31` plus a month is `2026-02-28`). The result is a date unless the input or the interval has a time of day, and `NULL` if the input is not a date. An `INTERVAL` on its own is an error.

## Null handling & control flow

| Function | Description |
| --- | --- |
| `coalesce` / `ifnull` / `nvl` | First non-`NULL` argument |
| `nullif` | `NULL` if the two arguments are equal |
| `CASE WHEN … THEN … ELSE … END` | Conditional expressions |
| `typeof` | Runtime type of a value |
| `iif(condition, a, b)` / `if` | `a` if the condition is true, else `b` |

## Aggregates

Usable with `GROUP BY`:

| Function | Description |
| --- | --- |
| `count(*)` / `count(DISTINCT col)` | Row / distinct-value count |
| `min` / `max` / `sum` / `avg` | Standard aggregates |
| `group_concat` / `string_agg` / `listagg(expr[, sep])` | Concatenate group values (default separator `,`) |
| `array_agg` / `json_agg` / `json_group_array` | Group values as a JSON array, `NULL`s included; expand it with `UNNEST` |
| `json_object_agg(key, value)` / `json_group_object` | Group pairs as a JSON object. A repeated key keeps the last value and `NULL` keys are skipped |
| `median` | Median of the numeric values |
| `percentile_cont(p) WITHIN GROUP (ORDER BY x)` | The value at fraction `p` (0 to 1) of the numeric values, interpolated |
| `percentile_disc(p) WITHIN GROUP (ORDER BY x)` | The first value whose position reaches fraction `p`, returned unchanged; text works too |
| `count_if(condition)` | Number of rows where the condition is true |
| `max_by(value, key)` / `min_by(value, key)` (`arg_max` / `arg_min`) | `value` from the row with the greatest / least `key`; the first of a tie |
| `any_value` | The first non-`NULL` value |
| `mode` | The most frequent non-`NULL` value; the first seen of a tie |
| `stddev` / `stddev_samp` / `stddev_pop` | Standard deviation (sample, sample, population) |
| `variance` / `var_samp` / `var_pop` | Variance (sample, sample, population) |
| `bool_and` / `every` / `bool_or` | Whether all / any values are true |

`group_concat`, `string_agg`, `array_agg` and the JSON aggregates take an `ORDER BY` inside the parentheses, which fixes the order of their input: `string_agg(content, ' > ' ORDER BY pre)`.

Every aggregate accepts `FILTER (WHERE …)`, and all but `max_by`, `min_by`, `percentile_cont` and `percentile_disc` accept `DISTINCT`:

```sql
SELECT count(*) FILTER (WHERE block_type = 'code') AS code_blocks,
       array_agg(DISTINCT lang) FILTER (WHERE lang <> '') AS languages
FROM blocks
```
