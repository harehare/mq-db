# Inventory and Statistics

<!-- verify: handbook -->

Counting what a corpus holds, for audits, migrations and dashboards.

## Blocks by type

```sql
SELECT block_type, count(*) AS blocks
FROM blocks
GROUP BY block_type
ORDER BY blocks DESC, block_type
```

```text
┌─────────────┬────────┐
│ block_type  │ blocks │
├─────────────┼────────┤
│ heading     │ 25     │
│ paragraph   │ 16     │
│ list        │ 14     │
│ table_cell  │ 12     │
│ code        │ 9      │
│ yaml        │ 7      │
│ table_align │ 1      │
└─────────────┴────────┘
(7 rows)
```

## Largest pages

```sql
SELECT path, block_count
FROM documents
ORDER BY block_count DESC, path
LIMIT 3
```

```text
┌──────────────────────────┬─────────────┐
│ path                     │ block_count │
├──────────────────────────┼─────────────┤
│ handbook/api/errors.md   │ 15          │
│ handbook/architecture.md │ 14          │
│ handbook/onboarding.md   │ 12          │
└──────────────────────────┴─────────────┘
(3 rows)
```

## Word count per page

```sql
SELECT d.path,
       sum(length(b.content) - length(replace(b.content, ' ', '')) + 1) AS words
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'paragraph'
GROUP BY d.path
ORDER BY words DESC, d.path
```

```text
┌───────────────────────────────┬───────┐
│ path                          │ words │
├───────────────────────────────┼───────┤
│ handbook/architecture.md      │ 35    │
│ handbook/api/auth.md          │ 31    │
│ handbook/onboarding.md        │ 29    │
│ handbook/runbooks/incident.md │ 28    │
│ handbook/glossary.md          │ 18    │
│ handbook/index.md             │ 9     │
│ handbook/runbooks/deploy.md   │ 9     │
└───────────────────────────────┴───────┘
(7 rows)
```

Splitting on spaces is a rough count, good for comparing pages rather than for billing.

## Longest paragraphs

Walls of text worth breaking up:

```sql
SELECT d.path, length(b.content) AS chars, substr(b.content, 1, 40) AS starts_with
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'paragraph'
ORDER BY chars DESC, d.path
LIMIT 3
```

```text
┌───────────────────────────────┬───────┬──────────────────────────────────────────┐
│ path                          │ chars │ starts_with                              │
├───────────────────────────────┼───────┼──────────────────────────────────────────┤
│ handbook/api/auth.md          │ 99    │ Clients exchange an API key for a short- │
│ handbook/api/auth.md          │ 86    │ Keys should be rotated every 90 days. Fa │
│ handbook/runbooks/incident.md │ 78    │ Page the on-call engineer and open an in │
└───────────────────────────────┴───────┴──────────────────────────────────────────┘
(3 rows)
```

## Repeated blocks

`content_hash` is equal for equal content wherever it appears, so grouping on it finds copy-pasted blocks and repeated labels:

```sql
SELECT block_type, min(content) AS content, count(*) AS copies
FROM blocks
GROUP BY content_hash, block_type
HAVING count(*) > 1
ORDER BY copies DESC, content
```

```text
┌────────────┬──────────────┬────────┐
│ block_type │ content      │ copies │
├────────────┼──────────────┼────────┤
│ list       │ Architecture │ 2      │
│ table_cell │ yes          │ 2      │
└────────────┴──────────────┴────────┘
(2 rows)
```

## Pages per owner

```sql
SELECT coalesce(properties->>'owner', '(none)') AS owner, count(*) AS pages
FROM documents
GROUP BY ALL
ORDER BY pages DESC, owner
```

```text
┌────────────┬───────┐
│ owner      │ pages │
├────────────┼───────┤
│ platform   │ 4     │
│ (none)     │ 2     │
│ people-ops │ 1     │
│ sre        │ 1     │
└────────────┴───────┘
(4 rows)
```

## Pages per directory

```sql
SELECT regexp_replace(path, '/[^/]*$', '') AS dir, count(*) AS pages, sum(block_count) AS blocks
FROM documents
GROUP BY ALL
ORDER BY dir
```

```text
┌───────────────────┬───────┬────────┐
│ dir               │ pages │ blocks │
├───────────────────┼───────┼────────┤
│ handbook          │ 4     │ 43     │
│ handbook/api      │ 2     │ 23     │
│ handbook/runbooks │ 2     │ 18     │
└───────────────────┴───────┴────────┘
(3 rows)
```

## Running total of blocks

Window functions work as in any SQL engine. Cumulative blocks in path order:

```sql
SELECT path, block_count,
       sum(block_count) OVER (ORDER BY path) AS running_total
FROM documents
ORDER BY path
```

```text
┌───────────────────────────────┬─────────────┬───────────────┐
│ path                          │ block_count │ running_total │
├───────────────────────────────┼─────────────┼───────────────┤
│ handbook/api/auth.md          │ 8           │ 8             │
│ handbook/api/errors.md        │ 15          │ 23            │
│ handbook/architecture.md      │ 14          │ 37            │
│ handbook/glossary.md          │ 7           │ 44            │
│ handbook/index.md             │ 10          │ 54            │
│ handbook/onboarding.md        │ 12          │ 66            │
│ handbook/runbooks/deploy.md   │ 9           │ 75            │
│ handbook/runbooks/incident.md │ 9           │ 84            │
└───────────────────────────────┴─────────────┴───────────────┘
(8 rows)
```

## Pages without code

`code_languages` is a JSON array on each document, so a page with no code fence has an empty one:

```sql
SELECT path, title
FROM documents
WHERE code_languages = '[]'
ORDER BY path
```

```text
┌───────────────────────────────┬──────────────────────┐
│ path                          │ title                │
├───────────────────────────────┼──────────────────────┤
│ handbook/api/errors.md        │ Error codes          │
│ handbook/glossary.md          │ Glossary             │
│ handbook/index.md             │ Engineering Handbook │
│ handbook/runbooks/incident.md │ Incident response    │
└───────────────────────────────┴──────────────────────┘
(4 rows)
```
