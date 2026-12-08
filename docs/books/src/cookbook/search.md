# Search

<!-- verify: handbook -->

Finding things: the SQL behind `mq-db find`, plus the filters `find` cannot express. `match()` is true when every term appears in a block, and `bm25()` ranks the hits; see [Full-Text Search](../reference/full-text-search.md).

## Find a phrase

The shortcut on the command line:

```bash
mq-db find "rollback" --files 'handbook/**/*.md'
```

The same search in SQL, ranked and with the page it came from:

```sql
SELECT d.path, b.block_type, bm25(b.content, 'rollback') AS relevance
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE match(b.content, 'rollback')
ORDER BY relevance DESC, d.path
```

```text
┌─────────────────────────────┬────────────┬───────────────────┐
│ path                        │ block_type │ relevance         │
├─────────────────────────────┼────────────┼───────────────────┤
│ handbook/runbooks/deploy.md │ code       │ 4.212270812691903 │
└─────────────────────────────┴────────────┴───────────────────┘
(1 row)
```

## Search only one kind of block

Narrow the search by block type. Here, only headings, which is how you find the page *about* a topic rather than pages that merely mention it:

```sql
SELECT d.path, b.content AS heading
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'heading' AND match(b.content, 'incident')
ORDER BY d.path
```

```text
┌───────────────────────────────┬───────────────────┐
│ path                          │ heading           │
├───────────────────────────────┼───────────────────┤
│ handbook/runbooks/incident.md │ Incident response │
└───────────────────────────────┴───────────────────┘
(1 row)
```

## Search inside code

Restrict to code fences of one language:

```sql
SELECT d.path, b.lang, b.content
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE b.block_type = 'code' AND b.lang = 'bash' AND b.content LIKE '%cargo%'
ORDER BY d.path
```

```text
┌────────────────────────┬──────┬────────────────────────────────────────────┐
│ path                   │ lang │ content                                    │
├────────────────────────┼──────┼────────────────────────────────────────────┤
│ handbook/onboarding.md │ bash │ rustup toolchain install stable cargo test │
└────────────────────────┴──────┴────────────────────────────────────────────┘
(1 row)
```

## Search within a section

`under()` limits the hits to what sits below a heading. Mentions of "token" that are inside the *Authentication API* page's own sections, not just anywhere:

```sql
SELECT d.path, b.content
FROM blocks b
JOIN documents d ON d.id = b.document_id
JOIN blocks h ON h.document_id = b.document_id
             AND h.block_type = 'heading' AND h.content = 'Authentication API'
WHERE under(b.pre, b.post, h.pre, h.post) AND match(b.content, 'token')
ORDER BY b.pre
```

```text
┌──────────────────────┬──────────────────────────────────────────────────────────────┐
│ path                 │ content                                                      │
├──────────────────────┼──────────────────────────────────────────────────────────────┤
│ handbook/api/auth.md │ Clients exchange an API key for a short-lived token, simila… │
│ handbook/api/auth.md │ Request a token                                              │
│ handbook/api/auth.md │ curl -X POST https://api.example.com/v1/token -H "X-Api-Key… │
│ handbook/api/auth.md │ { "token": "eyJ...", "expires_in": 3600 }                    │
└──────────────────────┴──────────────────────────────────────────────────────────────┘
(4 rows)
```

## Search by front matter

`properties` holds the front matter as JSON, so ownership and tags are plain filters. Pages owned by `platform` that mention a term:

```sql
SELECT d.path, b.content
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE d.properties->>'owner' = 'platform' AND match(b.content, 'token')
ORDER BY d.path, b.pre
```

```text
┌────────────────────────┬──────────────────────────────────────────────────────────────┐
│ path                   │ content                                                      │
├────────────────────────┼──────────────────────────────────────────────────────────────┤
│ handbook/api/auth.md   │ Clients exchange an API key for a short-lived token, simila… │
│ handbook/api/auth.md   │ Request a token                                              │
│ handbook/api/auth.md   │ curl -X POST https://api.example.com/v1/token -H "X-Api-Key… │
│ handbook/api/auth.md   │ { "token": "eyJ...", "expires_in": 3600 }                    │
│ handbook/api/errors.md │ Missing or expired token                                     │
└────────────────────────┴──────────────────────────────────────────────────────────────┘
(5 rows)
```

## Which pages mention several terms

`match()` needs every term in one block. To find pages that mention two terms *anywhere*, even in different blocks, test each term with its own `EXISTS`. Pages that mention both "rollback" and "canary":

```sql
SELECT d.path
FROM documents d
WHERE EXISTS (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND match(b.content, 'rollback'))
  AND EXISTS (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND match(b.content, 'canary'))
ORDER BY d.path
```

```text
┌─────────────────────────────┐
│ path                        │
├─────────────────────────────┤
│ handbook/runbooks/deploy.md │
└─────────────────────────────┘
(1 row)
```

## Where a term is used

A term-by-page tally: how many blocks of each page mention it, for deciding which page owns a topic.

```sql
SELECT d.path, count(*) AS blocks
FROM blocks b JOIN documents d ON d.id = b.document_id
WHERE match(b.content, 'error')
GROUP BY d.path
ORDER BY blocks DESC, d.path
```

```text
┌─────────────────────────────┬────────┐
│ path                        │ blocks │
├─────────────────────────────┼────────┤
│ handbook/api/errors.md      │ 2      │
│ handbook/api/auth.md        │ 1      │
│ handbook/index.md           │ 1      │
│ handbook/runbooks/deploy.md │ 1      │
└─────────────────────────────┴────────┘
(4 rows)
```
