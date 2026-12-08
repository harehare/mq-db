# Outline and Structure

<!-- verify: handbook -->

The shape of each page: its table of contents, how big each section is, and the lists and tables inside. Headings are blocks with `block_type = 'heading'` and a `depth`; everything under a heading shares its `pre`/`post` interval.

## Table of contents

Every heading, indented by depth, in reading order:

```sql
SELECT d.path, repeat('  ', b.depth - 1) || b.content AS heading
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND d.path LIKE '%/runbooks/%'
ORDER BY d.path, b.pre
```

```text
┌───────────────────────────────┬───────────────────┐
│ path                          │ heading           │
├───────────────────────────────┼───────────────────┤
│ handbook/runbooks/deploy.md   │ Deploying         │
│ handbook/runbooks/deploy.md   │   Steps           │
│ handbook/runbooks/incident.md │ Incident response │
│ handbook/runbooks/incident.md │   Declare         │
│ handbook/runbooks/incident.md │   Mitigate        │
│ handbook/runbooks/incident.md │   Review          │
└───────────────────────────────┴───────────────────┘
(6 rows)
```

## Headings per page

```sql
SELECT d.path, count(*) AS headings, max(b.depth) AS deepest
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading'
GROUP BY d.path
ORDER BY headings DESC, d.path
```

```text
┌───────────────────────────────┬──────────┬─────────┐
│ path                          │ headings │ deepest │
├───────────────────────────────┼──────────┼─────────┤
│ handbook/architecture.md      │ 6        │ 3       │
│ handbook/glossary.md          │ 4        │ 2       │
│ handbook/onboarding.md        │ 4        │ 3       │
│ handbook/runbooks/incident.md │ 4        │ 2       │
│ handbook/api/auth.md          │ 3        │ 2       │
│ handbook/runbooks/deploy.md   │ 2        │ 2       │
│ handbook/api/errors.md        │ 1        │ 1       │
│ handbook/index.md             │ 1        │ 1       │
└───────────────────────────────┴──────────┴─────────┘
(8 rows)
```

## Section sizes

How many blocks sit under each heading. Large sections are candidates for splitting:

```sql
SELECT d.path, h.content AS section, count(c.id) AS blocks
FROM blocks h
JOIN documents d ON d.id = h.document_id
JOIN blocks c ON c.document_id = h.document_id AND under(c.pre, c.post, h.pre, h.post)
WHERE h.block_type = 'heading' AND h.depth = 2
GROUP BY d.path, h.content
ORDER BY blocks DESC, d.path
LIMIT 5
```

```text
┌─────────────────────────────┬─────────────────┬────────┐
│ path                        │ section         │ blocks │
├─────────────────────────────┼─────────────────┼────────┤
│ handbook/architecture.md    │ Components      │ 6      │
│ handbook/runbooks/deploy.md │ Steps           │ 5      │
│ handbook/onboarding.md      │ First week      │ 3      │
│ handbook/api/auth.md        │ Request a token │ 2      │
│ handbook/architecture.md    │ Storage         │ 2      │
└─────────────────────────────┴─────────────────┴────────┘
(5 rows)
```

## The text of one section

Everything below a heading, without its sub-headings, ready to paste elsewhere:

```sql
SELECT c.block_type, c.content
FROM blocks h
JOIN blocks c ON c.document_id = h.document_id AND under(c.pre, c.post, h.pre, h.post)
WHERE h.block_type = 'heading' AND h.content = 'Steps' AND c.block_type <> 'heading'
ORDER BY c.pre
```

```text
┌────────────┬────────────────────────────────────────────────────────┐
│ block_type │ content                                                │
├────────────┼────────────────────────────────────────────────────────┤
│ list       │ Merge the pull request.                                │
│ list       │ Watch the pipeline, see the dashboard.                 │
│ list       │ Roll back with the command below if error rates climb. │
│ code       │ deployctl rollback --to previous                       │
│ code       │ strategy: canary steps: [10, 50, 100]                  │
└────────────┴────────────────────────────────────────────────────────┘
(5 rows)
```

## Section by anchor

`anchor` is a stable address for a block that survives edits elsewhere in the page. Use it to link to a heading or to find the same block again later:

```sql
SELECT d.path, b.anchor
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND d.path = 'handbook/runbooks/deploy.md'
ORDER BY b.pre
```

```text
┌─────────────────────────────┬─────────────────┐
│ path                        │ anchor          │
├─────────────────────────────┼─────────────────┤
│ handbook/runbooks/deploy.md │ deploying       │
│ handbook/runbooks/deploy.md │ deploying/steps │
└─────────────────────────────┴─────────────────┘
(2 rows)
```

## Link-heavy pages

Pages where many blocks hold links are usually index or hub pages:

```sql
SELECT d.path,
       count(DISTINCT b.id) AS blocks,
       count(DISTINCT l.block_id) AS blocks_with_links
FROM documents d
JOIN blocks b ON b.document_id = d.id
LEFT JOIN links l ON l.block_id = b.id
GROUP BY d.path
ORDER BY blocks_with_links DESC, d.path
LIMIT 3
```

```text
┌──────────────────────────┬────────┬───────────────────┐
│ path                     │ blocks │ blocks_with_links │
├──────────────────────────┼────────┼───────────────────┤
│ handbook/index.md        │ 10     │ 7                 │
│ handbook/api/auth.md     │ 8      │ 2                 │
│ handbook/architecture.md │ 14     │ 2                 │
└──────────────────────────┴────────┴───────────────────┘
(3 rows)
```

## Task lists

Checklist items are list blocks whose `properties` carry a `checked` flag. Open tasks across the corpus:

```sql
SELECT d.path, b.content
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'list' AND CAST(b.properties->>'checked' AS BOOLEAN) = false
ORDER BY d.path, b.pre
```

```text
┌────────────────────────┬────────────────────────────────────────────────┐
│ path                   │ content                                        │
├────────────────────────┼────────────────────────────────────────────────┤
│ handbook/onboarding.md │ Read the Architecture overview                 │
│ handbook/onboarding.md │ Shadow an on-call shift, see Incident response │
└────────────────────────┴────────────────────────────────────────────────┘
(2 rows)
```

## Tables

Table cells are blocks of type `table_cell`. Every cell of the error-code table, in order:

```sql
SELECT b.content
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'table_cell' AND d.path = 'handbook/api/errors.md'
ORDER BY b.pre
LIMIT 8
```

```text
┌──────────────────────────┐
│ content                  │
├──────────────────────────┤
│ Code                     │
│ Meaning                  │
│ Retry                    │
│ 401                      │
│ Missing or expired token │
│ no                       │
│ 429                      │
│ Rate limited             │
└──────────────────────────┘
(8 rows)
```
