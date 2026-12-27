# EXPLAIN / EXPLAIN ANALYZE

See which index (zone map, `BitmapIndex`, `BTreeIndex`, `HashIndex`, `TermIndex`, or full scan) a query's `WHERE`/`JOIN` resolves to, without running it. When more than one index is viable for the same `WHERE` clause, the choice is **cost-based**: each candidate's real matching-block count is read from its index, and the cheapest wins; `EXPLAIN` shows every candidate considered. A statement that only reads a store file loads documents on demand; there, the first scan of a document filters its blocks directly unless the index is `TermIndex`, because reading the index would take longer.

```bash
mq-db sql "EXPLAIN SELECT content FROM blocks WHERE block_type = 'code' AND lang = 'json'" --db store.mq-db
```

```text
┌──────────────────────┬────────────────────────────────────────────────────────────────────────┐
│ step                 │ detail                                                                 │
├──────────────────────┼────────────────────────────────────────────────────────────────────────┤
│ query:from           │ blocks (blocks)                                                        │
│ query:where          │ HashIndex(lang = 'json') used (est. 2 row(s); also considered:          │
│                       │   BitmapIndex(block_type IN (code)) [est. 289])                        │
│ query:zone-map       │ eligible via lang                                                       │
│ query:where-recheck  │ row-by-row (full predicate re-evaluated after scan)                     │
└──────────────────────┴────────────────────────────────────────────────────────────────────────┘
```

Add `ANALYZE` to also run the query and report actual row counts, document-skip counts, and timing:

```bash
mq-db sql "EXPLAIN ANALYZE SELECT * FROM blocks WHERE match(content, 'error handling')" --db store.mq-db
```

`ANALYZE` appends one `actual:<operator>[n]` row per executed operator, with its actual row count and wall-clock time (inclusive of nested work):

| Operator | Meaning |
|---|---|
| `scan` | `blocks` scan: rows emitted, index used, and documents skipped by zone map (when eligible) |
| `materialise` | FROM / JOIN materialisation: rows produced |
| `filter` | row-by-row `WHERE` recheck: rows in and rows kept |
| `project` | projection / aggregation / ORDER BY / LIMIT: rows out |
| `select` | the whole `SELECT`, including subqueries |

Streaming plans fuse filter and projection into the scan, so they report only `scan` and `select`.

`WITH` CTEs are described separately (`cte:<name>:...` steps) before the outer query; each `JOIN` reports whether it resolves to a hash join, a nested loop or a cross join, and how the joined table is read. A hash join uses the columns of `USING` or `NATURAL`, or every `=` in `ON` whose sides each read one table, such as `b.pre = a.pre + 1`. A `query:pushdown` step shows each condition applied to a table [before the join](index-layers.md#joins), and the index it uses. Only `SELECT` queries are supported; `EXPLAIN` on other statements is rejected.
