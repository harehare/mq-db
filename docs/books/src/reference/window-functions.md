# Window Functions and `QUALIFY`

<!-- verify: handbook -->

A window function computes a value for each row from a set of related rows (its *window*), without collapsing them the way `GROUP BY` does. The examples on this page run against the [sample handbook](../cookbook/index.md#the-sample-handbook).

## Ranking

Number the headings of each document in reading order:

```sql
SELECT document_id, content,
       row_number() OVER (PARTITION BY document_id ORDER BY pre) AS n
FROM blocks
WHERE block_type = 'heading' AND document_id IN (2, 7)
```

```text
┌─────────────┬───────────────────┬───┐
│ document_id │ content           │ n │
├─────────────┼───────────────────┼───┤
│ 2           │ Architecture      │ 1 │
│ 2           │ Components        │ 2 │
│ 2           │ API server        │ 3 │
│ 2           │ Worker            │ 4 │
│ 2           │ Storage           │ 5 │
│ 2           │ Open questions    │ 6 │
│ 7           │ Incident response │ 1 │
│ 7           │ Declare           │ 2 │
│ 7           │ Mitigate          │ 3 │
│ 7           │ Review            │ 4 │
└─────────────┴───────────────────┴───┘
(10 rows)
```

`PARTITION BY` splits the rows into independent windows; `ORDER BY` orders rows within each. Both are optional: `OVER ()` makes the whole result one window.

| Function | Value |
|---|---|
| `row_number()` | 1, 2, 3, … within the partition |
| `rank()` | Rank with gaps after ties (1, 1, 3) |
| `dense_rank()` | Rank without gaps (1, 1, 2) |
| `percent_rank()` | `(rank - 1) / (rows - 1)` |
| `cume_dist()` | Share of rows ordered at or before this one |
| `ntile(n)` | Bucket number from 1 to `n` |

## Neighbouring rows

`lag(expr [, offset [, default]])` and `lead(...)` read a value from an earlier or later row. Here, how far each heading jumps from the previous one:

```sql
SELECT d.path, b.content, b.depth,
       b.depth - lag(b.depth) OVER (PARTITION BY b.document_id ORDER BY b.pre) AS jump
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND d.path LIKE '%onboarding%'
```

```text
┌────────────────────────┬─────────────┬───────┬──────┐
│ path                   │ content     │ depth │ jump │
├────────────────────────┼─────────────┼───────┼──────┤
│ handbook/onboarding.md │ Onboarding  │ 1     │ NULL │
│ handbook/onboarding.md │ Accounts    │ 3     │ 2    │
│ handbook/onboarding.md │ Local setup │ 2     │ -1   │
│ handbook/onboarding.md │ First week  │ 2     │ 0    │
└────────────────────────┴─────────────┴───────┴──────┘
(4 rows)
```

`first_value(expr)`, `last_value(expr)` and `nth_value(expr, n)` read a value from a position in the window frame.

## Aggregates over a window

Every [aggregate](sql-functions.md#aggregates) except `percentile_cont` and `percentile_disc` accepts `OVER (...)`, also with `FILTER (WHERE ...)` before it, but not with `DISTINCT` or an `ORDER BY` of its own. With `ORDER BY` they become running totals; without it they cover the whole partition:

```sql
SELECT path, block_count,
       sum(block_count) OVER (ORDER BY path) AS running,
       round(100.0 * block_count / sum(block_count) OVER (), 1) AS pct
FROM documents
ORDER BY path
```

```text
┌───────────────────────────────┬─────────────┬─────────┬──────┐
│ path                          │ block_count │ running │ pct  │
├───────────────────────────────┼─────────────┼─────────┼──────┤
│ handbook/api/auth.md          │ 8           │ 8       │ 9.5  │
│ handbook/api/errors.md        │ 15          │ 23      │ 17.9 │
│ handbook/architecture.md      │ 14          │ 37      │ 16.7 │
│ handbook/glossary.md          │ 7           │ 44      │ 8.3  │
│ handbook/index.md             │ 10          │ 54      │ 11.9 │
│ handbook/onboarding.md        │ 12          │ 66      │ 14.3 │
│ handbook/runbooks/deploy.md   │ 9           │ 75      │ 10.7 │
│ handbook/runbooks/incident.md │ 9           │ 84      │ 10.7 │
└───────────────────────────────┴─────────────┴─────────┴──────┘
(8 rows)
```

### Frames

With `ORDER BY`, the default frame runs from the start of the partition to the current row and its ties. Set it explicitly with `ROWS BETWEEN`:

```sql
SELECT path, block_count,
       round(avg(block_count) OVER (ORDER BY path ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), 1) AS smoothed
FROM documents
ORDER BY path
```

```text
┌───────────────────────────────┬─────────────┬──────────┐
│ path                          │ block_count │ smoothed │
├───────────────────────────────┼─────────────┼──────────┤
│ handbook/api/auth.md          │ 8           │ 11.5     │
│ handbook/api/errors.md        │ 15          │ 12.3     │
│ handbook/architecture.md      │ 14          │ 12       │
│ handbook/glossary.md          │ 7           │ 10.3     │
│ handbook/index.md             │ 10          │ 9.7      │
│ handbook/onboarding.md        │ 12          │ 10.3     │
│ handbook/runbooks/deploy.md   │ 9           │ 10       │
│ handbook/runbooks/incident.md │ 9           │ 9        │
└───────────────────────────────┴─────────────┴──────────┘
(8 rows)
```

`ROWS` frames accept `UNBOUNDED PRECEDING`, `n PRECEDING`, `CURRENT ROW`, `n FOLLOWING` and `UNBOUNDED FOLLOWING`. `RANGE` and `GROUPS` frames support only `UNBOUNDED` and `CURRENT ROW` bounds.

## `QUALIFY`

`QUALIFY` filters on window results, the way `HAVING` filters on aggregates. It can refer to a `SELECT` alias. Keep only the first H2 of every document:

```sql
SELECT d.path, b.content AS first_h2
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND b.depth = 2
QUALIFY row_number() OVER (PARTITION BY b.document_id ORDER BY b.pre) = 1
ORDER BY d.path
```

```text
┌───────────────────────────────┬─────────────────┐
│ path                          │ first_h2        │
├───────────────────────────────┼─────────────────┤
│ handbook/api/auth.md          │ Request a token │
│ handbook/architecture.md      │ Components      │
│ handbook/glossary.md          │ Canary          │
│ handbook/onboarding.md        │ Local setup     │
│ handbook/runbooks/deploy.md   │ Steps           │
│ handbook/runbooks/incident.md │ Declare         │
└───────────────────────────────┴─────────────────┘
(6 rows)
```

## Named windows

Define a window once with `WINDOW` and reuse it:

```sql
SELECT content,
       row_number() OVER w AS n,
       count(*) OVER w AS so_far
FROM blocks
WHERE block_type = 'heading' AND document_id = 2
WINDOW w AS (ORDER BY pre)
```

```text
┌────────────────┬───┬────────┐
│ content        │ n │ so_far │
├────────────────┼───┼────────┤
│ Architecture   │ 1 │ 1      │
│ Components     │ 2 │ 2      │
│ API server     │ 3 │ 3      │
│ Worker         │ 4 │ 4      │
│ Storage        │ 5 │ 5      │
│ Open questions │ 6 │ 6      │
└────────────────┴───┴────────┘
(6 rows)
```

## Limits

A `SELECT` cannot combine window functions with `GROUP BY` or aggregates. Aggregate in a CTE first, then rank the result:

```sql
WITH per_lang AS (
  SELECT lang, count(*) AS n FROM blocks WHERE block_type = 'code' AND lang <> '' GROUP BY lang
)
SELECT lang, n, rank() OVER (ORDER BY n DESC) AS r FROM per_lang ORDER BY r, lang
```

```text
┌──────┬───┬───┐
│ lang │ n │ r │
├──────┼───┼───┤
│ bash │ 3 │ 1 │
│ rust │ 2 │ 2 │
│ json │ 1 │ 3 │
│ sql  │ 1 │ 3 │
│ yaml │ 1 │ 3 │
└──────┴───┴───┘
(5 rows)
```

- A running `string_agg`, `array_agg` or similar repeats the earlier rows in every row. One that builds more than 100,000,000 bytes in total is an error.
- Window functions are allowed in the `SELECT` list, `ORDER BY` and `QUALIFY`, not in `WHERE`.
- `NULL` sorts first in ascending order and last in descending order unless `NULLS FIRST` / `NULLS LAST` says otherwise.
