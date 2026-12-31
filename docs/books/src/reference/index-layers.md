# Index Layers

`mq-db` applies three complementary index layers, cheapest-first:

```text
SQL Query
   │
   ▼
Layer 1: Zone Maps (document skip) ────skip───▶ ✗ irrelevant docs
   │ relevant docs
   ▼
Layer 2: Interval Index (section scope)
   │ candidate blocks
   ▼
Layer 3: Secondary Indexes (block lookup)
   │  BitmapIndex · BTreeIndex · HashIndex
   │  (no hint ──▶ Full Scan)
   ▼
Result Rows
```

## Layer 1: Zone Maps (document-level skip)

Built once per document and stored in the `.mq-db` file. Checked before any block is read.

**Via SQL**: `SqlEngine` derives a skip automatically from the `WHERE` clause, for a single, non-`JOIN`ed `SELECT ... FROM blocks` (for joins, see [Joins](#joins)):

| `WHERE` conjunct | Skips documents where… |
| --- | --- |
| `lang = 'X'` | `code_languages` doesn't contain `X` |
| `depth = N` (`N > 0`) | `N` exceeds `max_heading_depth` |
| `id = N` or `id IN (...)` on `blocks` | The document's blocks don't include that `id` |
| `block_type = 'heading' AND content = 'X'` | `heading_contents` has no case-insensitive match for `X` |

## Layer 2: Interval Index (section hierarchy)

Heading hierarchy is encoded as `(pre, post)` pairs via Pre-Post Order (Nested Set) traversal:

```text
# Doc                 pre=0  · post=11
├── ## Section A      pre=2  · post=7
│   ├── Paragraph     pre=3  · post=4
│   └── Code          pre=5  · post=6
└── ## Section B      pre=8  · post=11
    └── Paragraph     pre=9  · post=10
```

`A is_under B` ↔ `B.pre < A.pre AND A.post < B.post`: `O(1)`, no tree traversal. This is exactly what the SQL [`under()`](sql-functions.md) function and the Rust `.under_heading()` query-builder method check.

## Layer 3: Secondary Indexes (block-level fast lookup)

| Index | Column(s) | Structure | Complexity |
| --- | --- | --- | --- |
| `BitmapIndex` | `block_type` | Inverted list per type | `O(1)` key + `O(k)` iterate |
| `BTreeIndex` | `pre`, `post` | `BTreeMap` | `O(log n)` point, `O(log n + k)` range |
| `HashIndex` | `content`, `lang`, `depth` | `HashMap` | `O(1)` average |

SQL predicate pushdown picks an `IndexHint` based on the shape of the `WHERE` predicate:

| `WHERE` predicate | Index used |
| --- | --- |
| `block_type = '...'` | `BitmapIndex` |
| `pre = N` | `BTreeIndex` (point lookup) |
| `pre BETWEEN N AND M` | `BTreeIndex` (range scan) |
| `content = '...'` | `HashIndex` |
| `lang = '...'` | `HashIndex` |
| `depth = N` | `HashIndex` |
| anything else | Full scan |

### Custom tables

A `PRIMARY KEY` or `UNIQUE` of a [custom table](sql-ddl.md) is an index too. `SELECT`, `UPDATE` and `DELETE` use it when `WHERE` sets each of its columns with `=` or `IN (...)` to constants, joined by `AND`; other conditions may follow. `INSERT` and `ON CONFLICT` use it to find rows with the same key. It is kept in memory only and built the first time it is needed. `EXPLAIN` shows it as `unique key lookup (id)`. A [`CREATE INDEX`](sql-ddl.md#indexes) does the same for other columns, where many rows may have the same values. Any other condition reads the whole table.

### Joins

In a `JOIN` (or comma join), each `WHERE` conjunct that names only one table is applied to that table before joining, using the indexes and zone maps above for `blocks`. The whole `WHERE` and `ON` still run after the join. This applies when:

- every table is `blocks`, `documents`, `links` or a custom table (not a CTE, view or subquery), and the joins are `INNER`, `LEFT` or `CROSS` (not `RIGHT`, `FULL`, `USING` or `NATURAL`)
- the table is not on the right side of a `LEFT JOIN`
- the conjunct uses only comparisons, `AND`/`OR`/`NOT`, `IN (...)`, `BETWEEN`, `LIKE`, `IS NULL`, `+ - *`, `||` and `lower`/`upper`/`length`/`abs`/`trim` (no subqueries, `/`, or other functions)

An `ON` conjunct that names only the joined table is applied the same way, including for the right side of a `LEFT JOIN`. In an inner join, one that names an earlier table is too.

An integer constant also crosses a join key: with `d.id = 1` and `ON d.id = b.document_id`, `b.document_id = 1` is applied to `blocks`. This covers the integer columns of `blocks`, `documents` and `links` (`id`, `document_id`, `block_id`, `pre`, `post`, `depth`, `block_count`, `max_heading_depth`).

```sql
-- blocks is narrowed by the bitmap index before the join
SELECT d.path, b.content
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'code' AND b.lang = 'rust';
```

### Views

A `WHERE` on a view, in a `FROM` without joins, is also applied inside the view, so that indexes and zone maps serve it. This applies when the view is a `SELECT` from one table (not a CTE or another view) without joins, `DISTINCT`, aggregates, window functions, `LIMIT` or `WITH`, and was created without column names. A condition moves in when it has the form listed under [Joins](#joins) and reads only columns that the view copies unchanged.

```sql
CREATE VIEW headings AS SELECT content, document_id FROM blocks WHERE block_type = 'heading';

-- reads the headings of one document, not of all of them
SELECT content FROM headings WHERE document_id = 5;
```

### Correlated subqueries

A subquery that names a column of the outer query runs once for each outer row. When the outer query reads many rows, an uncorrelated form runs the subquery once and is usually faster:

```sql
-- once per document
SELECT path FROM documents d
WHERE EXISTS (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND b.block_type = 'code');

-- once
SELECT path FROM documents
WHERE id IN (SELECT document_id FROM blocks WHERE block_type = 'code');
```

When the outer query keeps only a few rows, such as with `id = 5`, the `EXISTS` form can be the faster one.
