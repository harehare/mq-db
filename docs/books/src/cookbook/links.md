# Links

<!-- verify: handbook -->

Every link, image and reference in the corpus is a row in the `links` table:

| Column | Meaning |
|---|---|
| `document_id` | Document the link is in |
| `block_id` | Block the link is in |
| `kind` | `link`, `image`, `ref` (reference link) or `image_ref` |
| `url` | Target as written |
| `text` | Link text or image alt text |
| `title` | Optional title |

## Resolve relative links

Links are written relative to the page they are in. This CTE turns each one into a path you can compare with `documents.path`, dropping any `#anchor`; the recipes below start from it:

```sql
WITH resolved AS (
  SELECT d.path AS source, l.url,
         regexp_replace(d.path, '[^/]*$', '') || regexp_replace(l.url, '#.*$', '') AS target
  FROM links l JOIN documents d ON d.id = l.document_id
  WHERE l.kind = 'link' AND l.url NOT LIKE 'http%' AND l.url NOT LIKE '#%'
)
SELECT source, url, target FROM resolved ORDER BY source, url
```

```text
┌───────────────────────────────┬──────────────────────┬─────────────────────────────────┐
│ source                        │ url                  │ target                          │
├───────────────────────────────┼──────────────────────┼─────────────────────────────────┤
│ handbook/api/auth.md          │ errors.md            │ handbook/api/errors.md          │
│ handbook/architecture.md      │ api/auth.md          │ handbook/api/auth.md            │
│ handbook/glossary.md          │ api/auth.md          │ handbook/api/auth.md            │
│ handbook/glossary.md          │ architecture.md      │ handbook/architecture.md        │
│ handbook/index.md             │ api/auth.md          │ handbook/api/auth.md            │
│ handbook/index.md             │ api/errors.md        │ handbook/api/errors.md          │
│ handbook/index.md             │ architecture.md      │ handbook/architecture.md        │
│ handbook/index.md             │ onboarding.md        │ handbook/onboarding.md          │
│ handbook/index.md             │ runbooks/deploy.md   │ handbook/runbooks/deploy.md     │
│ handbook/index.md             │ runbooks/incident.md │ handbook/runbooks/incident.md   │
│ handbook/index.md             │ style-guide.md       │ handbook/style-guide.md         │
│ handbook/onboarding.md        │ architecture.md      │ handbook/architecture.md        │
│ handbook/onboarding.md        │ runbooks/incident.md │ handbook/runbooks/incident.md   │
│ handbook/runbooks/deploy.md   │ dashboards.md        │ handbook/runbooks/dashboards.md │
│ handbook/runbooks/incident.md │ deploy.md            │ handbook/runbooks/deploy.md     │
└───────────────────────────────┴──────────────────────┴─────────────────────────────────┘
(15 rows)
```

`regexp_replace(path, '[^/]*$', '')` keeps a path's directory. The CTE does not normalise `../`; for a tree that uses it, add a `regexp_replace` that removes `dir/../` segments.

## Broken links

Links whose target is not a document in the corpus:

```sql
WITH resolved AS (
  SELECT d.path AS source, l.url,
         regexp_replace(d.path, '[^/]*$', '') || regexp_replace(l.url, '#.*$', '') AS target
  FROM links l JOIN documents d ON d.id = l.document_id
  WHERE l.kind = 'link' AND l.url NOT LIKE 'http%' AND l.url NOT LIKE '#%'
)
SELECT r.source, r.url
FROM resolved r LEFT JOIN documents t ON t.path = r.target
WHERE t.id IS NULL
ORDER BY r.source
```

```text
┌─────────────────────────────┬────────────────┐
│ source                      │ url            │
├─────────────────────────────┼────────────────┤
│ handbook/index.md           │ style-guide.md │
│ handbook/runbooks/deploy.md │ dashboards.md  │
└─────────────────────────────┴────────────────┘
(2 rows)
```

## Orphan pages

Pages that no other page links to, so readers can only find them by search:

```sql
WITH resolved AS (
  SELECT d.path AS source,
         regexp_replace(d.path, '[^/]*$', '') || regexp_replace(l.url, '#.*$', '') AS target
  FROM links l JOIN documents d ON d.id = l.document_id
  WHERE l.kind = 'link' AND l.url NOT LIKE 'http%'
)
SELECT path FROM documents
WHERE path NOT IN (SELECT target FROM resolved WHERE source <> target)
  AND path NOT LIKE '%/index.md'
ORDER BY path
```

```text
┌──────────────────────┐
│ path                 │
├──────────────────────┤
│ handbook/glossary.md │
└──────────────────────┘
(1 row)
```

The `index.md` filter skips the entry page, which nothing needs to link to.

## Most linked pages

```sql
WITH resolved AS (
  SELECT regexp_replace(d.path, '[^/]*$', '') || regexp_replace(l.url, '#.*$', '') AS target
  FROM links l JOIN documents d ON d.id = l.document_id
  WHERE l.kind = 'link' AND l.url NOT LIKE 'http%'
)
SELECT target, count(*) AS inbound
FROM resolved
GROUP BY target
ORDER BY inbound DESC, target
LIMIT 3
```

```text
┌──────────────────────────┬─────────┐
│ target                   │ inbound │
├──────────────────────────┼─────────┤
│ handbook/api/auth.md     │ 3       │
│ handbook/architecture.md │ 3       │
│ handbook/api/errors.md   │ 2       │
└──────────────────────────┴─────────┘
(3 rows)
```

## External links by domain

```sql
SELECT regexp_extract(url, '^https?://([^/]+)', 1) AS domain, count(*) AS links
FROM links
WHERE url LIKE 'http%'
GROUP BY ALL
ORDER BY links DESC
```

```text
┌──────────────────────┬───────┐
│ domain               │ links │
├──────────────────────┼───────┤
│ datatracker.ietf.org │ 1     │
│ www.postgresql.org   │ 1     │
└──────────────────────┴───────┘
(2 rows)
```
