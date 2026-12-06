# Documentation Health Checks

<!-- verify: handbook -->

Structural problems that linters for prose miss. Every recipe here returns the rows that need attention, so an empty result means the check passed; see [CI](#run-the-checks-in-ci) for failing a build on them.

## Skipped heading levels

A heading that jumps more than one level deeper than the one before it (`#` straight to `###`) breaks the outline and screen-reader navigation. `lag()` reads the previous heading's depth:

```sql
SELECT d.path, b.content, b.depth,
       b.depth - lag(b.depth) OVER (PARTITION BY b.document_id ORDER BY b.pre) AS jump
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading'
QUALIFY jump > 1
ORDER BY d.path
```

```text
┌────────────────────────┬──────────┬───────┬──────┐
│ path                   │ content  │ depth │ jump │
├────────────────────────┼──────────┼───────┼──────┤
│ handbook/onboarding.md │ Accounts │ 3     │ 2    │
└────────────────────────┴──────────┴───────┴──────┘
(1 row)
```

## Empty sections

A heading with nothing under it, usually a placeholder someone forgot. `under()` checks whether any block sits inside the heading's section:

```sql
SELECT d.path, h.content AS heading
FROM blocks h JOIN documents d ON d.id = h.document_id
WHERE h.block_type = 'heading'
  AND NOT EXISTS (
    SELECT 1 FROM blocks c
    WHERE c.document_id = h.document_id AND under(c.pre, c.post, h.pre, h.post)
  )
ORDER BY d.path
```

```text
┌──────────────────────────┬────────────────┐
│ path                     │ heading        │
├──────────────────────────┼────────────────┤
│ handbook/architecture.md │ Open questions │
└──────────────────────────┴────────────────┘
(1 row)
```

## One H1 per page

Pages with no top-level heading, or more than one:

```sql
SELECT path, count(b.id) AS h1s
FROM documents d
LEFT JOIN blocks b ON b.document_id = d.id AND b.block_type = 'heading' AND b.depth = 1
GROUP BY path
HAVING count(b.id) <> 1
```

```text
┌──────────────────────┬─────┐
│ path                 │ h1s │
├──────────────────────┼─────┤
│ handbook/glossary.md │ 2   │
└──────────────────────┴─────┘
(1 row)
```

## Open task items

Unchecked `- [ ]` items, with the section they are in:

```sql
SELECT d.path, h.content AS section, t.content AS task
FROM blocks t
JOIN documents d ON d.id = t.document_id
JOIN blocks h ON h.document_id = t.document_id AND h.block_type = 'heading'
             AND under(t.pre, t.post, h.pre, h.post)
WHERE t.block_type = 'list' AND t.properties->>'checked' = false
QUALIFY row_number() OVER (PARTITION BY t.id ORDER BY h.pre DESC) = 1
ORDER BY d.path, t.pre
```

```text
┌────────────────────────┬────────────┬────────────────────────────────────────────────┐
│ path                   │ section    │ task                                           │
├────────────────────────┼────────────┼────────────────────────────────────────────────┤
│ handbook/onboarding.md │ First week │ Read the Architecture overview                 │
│ handbook/onboarding.md │ First week │ Shadow an on-call shift, see Incident response │
└────────────────────────┴────────────┴────────────────────────────────────────────────┘
(2 rows)
```

Joining on `under()` matches every enclosing heading; `QUALIFY ... ORDER BY h.pre DESC` keeps the nearest one.

## An outline of every page

Not a check, but handy when reviewing structure:

```sql
SELECT d.path, repeat('  ', b.depth - 1) || b.content AS outline
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND d.path LIKE '%architecture%'
ORDER BY b.pre
```

```text
┌──────────────────────────┬──────────────────┐
│ path                     │ outline          │
├──────────────────────────┼──────────────────┤
│ handbook/architecture.md │ Architecture     │
│ handbook/architecture.md │   Components     │
│ handbook/architecture.md │     API server   │
│ handbook/architecture.md │     Worker       │
│ handbook/architecture.md │   Storage        │
│ handbook/architecture.md │   Open questions │
└──────────────────────────┴──────────────────┘
(6 rows)
```

## Run the checks in CI

`--files` needs no index, and `-F json` prints `[]` when nothing was found, so a check can fail a build:

```bash
out=$(mq-db sql -F json --files 'docs/**/*.md' "
  SELECT d.path, b.content
  FROM blocks b JOIN documents d ON d.id = b.document_id
  WHERE b.block_type = 'heading'
  QUALIFY b.depth - lag(b.depth) OVER (PARTITION BY b.document_id ORDER BY b.pre) > 1")
if [ "$out" != "[]" ]; then
  echo "Skipped heading levels:"; echo "$out"; exit 1
fi
```
