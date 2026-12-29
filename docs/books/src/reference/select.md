# Queries (`SELECT`)

<!-- verify: handbook -->

mq-db runs standard `SELECT` statements: `WHERE`, `JOIN` (inner, left, right, full, cross, with `ON`, `USING` or `NATURAL`), `GROUP BY` / `HAVING`, `ORDER BY`, `LIMIT` / `OFFSET`, `DISTINCT`, `UNION` / `INTERSECT` / `EXCEPT`, subqueries and [CTEs](cte.md). A subquery in `ON` cannot read the joined tables; move that condition to `WHERE`. This page covers the parts that go beyond that, plus how values are typed. The examples run against the [sample handbook](../cookbook/index.md#the-sample-handbook).

`x = ANY(…)` is `x IN (…)` and `x <> ALL(…)` is `x NOT IN (…)`, over an `ARRAY[…]` or a subquery; `x = ANY(column)` looks into a stored JSON array, as `array_contains` does. Rows compare value by value, as in `(depth, lang) = (2, 'rust')` or `(a, b) IN ((1, 2), (3, 4))`; a row cannot be compared with a subquery.

## `DISTINCT ON`

`SELECT DISTINCT ON (expr, …)` keeps the first row of each value of the expressions, in `ORDER BY` order. Start the `ORDER BY` with the same expressions, then add what decides which row wins:

```sql
-- The first heading of each document
SELECT DISTINCT ON (document_id) document_id, content
FROM blocks
WHERE block_type = 'heading'
ORDER BY document_id, pre
```

It cannot be combined with `GROUP BY` or aggregates.

## Unsupported SQL

A clause, operator or function that mq-db does not implement is an error (`unsupported: ...`), not ignored.

## Typed results

Every value keeps its type (integer, float, text, boolean or `NULL`) through CTEs, views, subqueries, joins and set operations, so `'007'` stays text and `7` stays a number:

```sql
WITH t AS (SELECT '007' AS code, 7 AS n, 1.5 AS f, NULL AS missing)
SELECT code, typeof(code), n, typeof(n), f, typeof(f), typeof(missing) FROM t
```

```text
┌──────┬────────┬───┬─────────┬─────┬────────┬────────┐
│ code │ typeof │ n │ typeof  │ f   │ typeof │ typeof │
├──────┼────────┼───┼─────────┼─────┼────────┼────────┤
│ 007  │ text   │ 7 │ integer │ 1.5 │ float  │ null   │
└──────┴────────┴───┴─────────┴─────┴────────┴────────┘
(1 row)
```

JSON output (`-F json`) writes numbers as numbers, text as strings and `NULL` as `null`. `SUM` over integers returns an integer.

> Custom tables created with `CREATE TABLE` store their cells as text, and `NULL` is kept as `NULL`; numeric-looking text compares and sums like a number. `UNIQUE` lets any number of rows hold `NULL`.

## `NULL`

`NULL` follows standard SQL: a comparison with `NULL` is unknown, not true or false, and a row is kept by `WHERE`, `ON` or `HAVING` only when the condition is true. So `x = NULL` and `x <> 1` both skip the rows where `x` is `NULL`; use `x IS NULL`, `x IS NOT NULL`, or `IS [NOT] DISTINCT FROM` to test for it.

| Expression | Result |
| ---------- | ------ |
| `NULL = NULL`, `NULL <> 1`, `NULL < 1` | `NULL` |
| `NOT NULL` | `NULL` |
| `FALSE AND NULL`, `TRUE OR NULL` | `FALSE`, `TRUE` |
| `TRUE AND NULL`, `FALSE OR NULL` | `NULL` |
| `1 IN (2, NULL)`, `1 NOT IN (2, NULL)` | `NULL`, `NULL` |
| `NULL IN (1, 2)` | `NULL` |
| `x BETWEEN 1 AND NULL` | `NULL`, or `FALSE` when `x < 1` |
| `NULL IS NOT DISTINCT FROM NULL` | `TRUE` |

A join never matches `NULL` keys, so `a JOIN b ON a.k = b.k` drops rows where either `k` is `NULL`, and a `LEFT JOIN` keeps them with `NULL` on the right. `GROUP BY`, `DISTINCT` and the set operations treat `NULL`s as equal to each other. `count(x)` skips `NULL`s, and `count(*)` counts rows. `ORDER BY` puts `NULL` first when ascending.

## Shorthands

`GROUP BY ALL` groups by every `SELECT` item that is not an aggregate. `ORDER BY 2` and `GROUP BY 1` refer to `SELECT` items by position, and `GROUP BY kind` may name a `SELECT` alias unless the input has a column `kind`:

```sql
SELECT block_type, count(*) AS n FROM blocks GROUP BY ALL ORDER BY 2 DESC, 1 LIMIT 4
```

```text
┌────────────┬────┐
│ block_type │ n  │
├────────────┼────┤
│ heading    │ 25 │
│ paragraph  │ 16 │
│ list       │ 14 │
│ table_cell │ 12 │
└────────────┴────┘
(4 rows)
```

`SELECT * EXCLUDE (content, properties) FROM blocks` selects every column but those; it also works as `b.* EXCLUDE (…)`.

A quoted name may hold a dot, such as a `"p.id"` header in a CSV file. `"p.id"` is then that column, while `p.id` is the column `id` of the table `p`. A name that matches no column is an error, and so is a qualifier that names no table in `FROM`.

## Subqueries in `FROM`

A subquery in `FROM` needs an alias. Column aliases after it rename its columns:

```sql
SELECT t.kind, t.total
FROM (SELECT block_type, count(*) FROM blocks GROUP BY block_type) AS t(kind, total)
WHERE t.total > 10
ORDER BY t.total DESC
```

```text
┌────────────┬───────┐
│ kind       │ total │
├────────────┼───────┤
│ heading    │ 25    │
│ paragraph  │ 16    │
│ list       │ 14    │
│ table_cell │ 12    │
└────────────┴───────┘
(4 rows)
```

A subquery in the `SELECT` list must return one row and one column. It can read the outer row, as can a subquery in `ORDER BY`, except in a query that aggregates or groups:

```sql
SELECT path, block_count,
       (SELECT max(block_count) FROM documents) AS largest
FROM documents
ORDER BY block_count DESC
LIMIT 3
```

```text
┌──────────────────────────┬─────────────┬─────────┐
│ path                     │ block_count │ largest │
├──────────────────────────┼─────────────┼─────────┤
│ handbook/api/errors.md   │ 15          │ 15      │
│ handbook/architecture.md │ 14          │ 15      │
│ handbook/onboarding.md   │ 12          │ 15      │
└──────────────────────────┴─────────────┴─────────┘
(3 rows)
```

## `UNNEST`

`UNNEST(array)` expands a JSON array into one row per element. Use it after a comma or in a `JOIN` to expand a column of each row, such as `documents.tags`:

```sql
SELECT t.tag, count(*) AS docs
FROM documents d, UNNEST(d.tags) AS t(tag)
GROUP BY t.tag
ORDER BY docs DESC, t.tag
```

```text
┌──────────┬──────┐
│ tag      │ docs │
├──────────┼──────┤
│ api      │ 2    │
│ ops      │ 2    │
│ security │ 2    │
│ design   │ 1    │
│ meta     │ 1    │
│ people   │ 1    │
│ setup    │ 1    │
└──────────┴──────┘
(7 rows)
```

- `WITH ORDINALITY` adds a 1-based position column: `UNNEST(d.tags) WITH ORDINALITY AS t(tag, i)`.
- A comma or inner join drops rows whose array is empty. `LEFT JOIN UNNEST(...) ON true` keeps them with `NULL`:

```sql
SELECT d.path, t.tag
FROM documents d LEFT JOIN UNNEST(d.tags) AS t(tag) ON true
WHERE d.path LIKE '%glossary%' OR d.path LIKE '%incident%'
ORDER BY d.path, t.tag
```

```text
┌───────────────────────────────┬──────────┐
│ path                          │ tag      │
├───────────────────────────────┼──────────┤
│ handbook/glossary.md          │ NULL     │
│ handbook/runbooks/incident.md │ ops      │
│ handbook/runbooks/incident.md │ security │
└───────────────────────────────┴──────────┘
(3 rows)
```

## `json_each`

`json_each(json)` returns `key`, `value` and `type` for each member of an object (or element of an array, keyed from 0). Like `UNNEST`, it can read a column of the tables before it, such as the front matter in `documents.properties`:

```sql
SELECT p.key, count(*) AS documents
FROM documents d, json_each(d.properties) AS p
GROUP BY p.key
ORDER BY documents DESC
```

Nested objects and arrays come back as JSON text, `NULL` gives no rows, and any other value is an error.

## `generate_series`

`generate_series(start, stop[, step])` returns a `value` column counting from `start` to `stop`, both included. Integers take an integer `step` (default 1, negative to count down). Dates take a unit: `'day'` (default), `'week'`, `'month'`, `'quarter'` or `'year'`. Join it to show the gaps in a series, such as months without a document:

```sql
SELECT strftime('%Y-%m', m.month) AS month, count(d.id) AS documents
FROM generate_series('2026-01-01', '2026-12-01', 'month') AS m(month)
LEFT JOIN documents d ON date_trunc('month', d.properties->>'date') = m.month
GROUP BY m.month
ORDER BY m.month
```

An argument may be a subquery or read the tables before it, as in `generate_series(1, (SELECT max(depth) FROM blocks))`. A `NULL` argument gives no rows. A call that would return more than 1,000,000 rows is an error.

## chunks

`chunks([max_chars [, doc_id]])` cuts documents into pieces of Markdown to embed or search. A chunk stays within one section and `max_chars` characters (default 2000). Lists and tables are never cut, so one of them, or a single block, may be longer. A heading with nothing but subsections under it is left out, since `section_path` of their chunks names it.

| Column | Meaning |
|---|---|
| `doc_id`, `path` | The document |
| `chunk` | Position within the document, from 0 |
| `section_path` | JSON array of the headings the chunk is under |
| `anchor` | `blocks.anchor` of its first block |
| `content` | The Markdown, rebuilt from the blocks. Inline markup is kept; the source's exact spelling may not be |

```sql
SELECT path, anchor, content FROM chunks(1200)
```

## `SUMMARIZE`

`SUMMARIZE <table>` or `SUMMARIZE <SELECT ...>` profiles every column: type, minimum, maximum, distinct count, average (numeric columns), most common value, count, and `NULL` count and percentage.

```sql
SUMMARIZE SELECT path, block_count, max_heading_depth FROM documents
```

```text
┌───────────────────┬─────────────┬──────────────────────┬───────────────────────────────┬────────┬──────┬──────────────────────┬───────┬────────────┬─────────────────┐
│ column_name       │ column_type │ min                  │ max                           │ unique │ avg  │ top                  │ count │ null_count │ null_percentage │
├───────────────────┼─────────────┼──────────────────────┼───────────────────────────────┼────────┼──────┼──────────────────────┼───────┼────────────┼─────────────────┤
│ path              │ text        │ handbook/api/auth.md │ handbook/runbooks/incident.md │ 8      │ NULL │ handbook/api/auth.md │ 8     │ 0          │ 0               │
│ block_count       │ integer     │ 7                    │ 15                            │ 7      │ 10.5 │ 9                    │ 8     │ 0          │ 0               │
│ max_heading_depth │ integer     │ 1                    │ 3                             │ 3      │ 2    │ 2                    │ 8     │ 0          │ 0               │
└───────────────────┴─────────────┴──────────────────────┴───────────────────────────────┴────────┴──────┴──────────────────────┴───────┴────────────┴─────────────────┘
(3 rows)
```

## `VALUES`

A `VALUES` list is a table. Its columns are named `column1`, `column2`, …:

```sql
SELECT column1 AS lang, column2 AS label
FROM (VALUES ('rust', 'Rust'), ('bash', 'Shell')) AS v
ORDER BY 1
```

```text
┌──────┬───────┐
│ lang │ label │
├──────┼───────┤
│ bash │ Shell │
│ rust │ Rust  │
└──────┴───────┘
(2 rows)
```
