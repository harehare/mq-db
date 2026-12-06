# Code Blocks

<!-- verify: handbook -->

Fenced code blocks are rows with `block_type = 'code'`. `lang` is the fence's info string up to the first space, or `''` for a bare fence (and for every non-code block); anything after it is in `properties->>'meta'`. `content` is the code itself.

## Languages in use

```sql
SELECT coalesce(nullif(lang, ''), '(none)') AS lang, count(*) AS blocks, count(DISTINCT document_id) AS docs
FROM blocks
WHERE block_type = 'code'
GROUP BY ALL
ORDER BY blocks DESC, lang
```

```text
┌────────┬────────┬──────┐
│ lang   │ blocks │ docs │
├────────┼────────┼──────┤
│ bash   │ 3      │ 3    │
│ rust   │ 2      │ 1    │
│ (none) │ 1      │ 1    │
│ json   │ 1      │ 1    │
│ sql    │ 1      │ 1    │
│ yaml   │ 1      │ 1    │
└────────┴────────┴──────┘
(6 rows)
```

`documents.code_languages` holds the same per document, and the query planner uses it to skip documents without a matching language.

## Every shell command, with its section

```sql
SELECT d.path, h.content AS section, c.content AS command
FROM blocks c
JOIN documents d ON d.id = c.document_id
JOIN blocks h ON h.document_id = c.document_id AND h.block_type = 'heading'
             AND under(c.pre, c.post, h.pre, h.post)
WHERE c.block_type = 'code' AND c.lang = 'bash'
QUALIFY row_number() OVER (PARTITION BY c.id ORDER BY h.pre DESC) = 1
ORDER BY d.path, c.pre
```

```text
┌─────────────────────────────┬─────────────────┬──────────────────────────────────────────────────────────────┐
│ path                        │ section         │ command                                                      │
├─────────────────────────────┼─────────────────┼──────────────────────────────────────────────────────────────┤
│ handbook/api/auth.md        │ Request a token │ curl -X POST https://api.example.com/v1/token -H "X-Api-Key… │
│ handbook/onboarding.md      │ Local setup     │ rustup toolchain install stable cargo test                   │
│ handbook/runbooks/deploy.md │ Steps           │ deployctl rollback --to previous                             │
└─────────────────────────────┴─────────────────┴──────────────────────────────────────────────────────────────┘
(3 rows)
```

## Code under one heading

`under()` limits a query to one section, including its subsections:

```sql
WITH s AS (
  SELECT document_id, pre, post FROM blocks
  WHERE block_type = 'heading' AND content = 'Components'
)
SELECT b.lang, b.content
FROM blocks b JOIN s ON b.document_id = s.document_id
WHERE b.block_type = 'code' AND under(b.pre, b.post, s.pre, s.post)
ORDER BY b.pre
```

```text
┌──────┬──────────────────────────────────────────────────────┐
│ lang │ content                                              │
├──────┼──────────────────────────────────────────────────────┤
│ rust │ fn main() {     server::run("0.0.0.0:8080"); }       │
│ rust │ loop {     let job = queue.pop()?;     job.run()?; } │
└──────┴──────────────────────────────────────────────────────┘
(2 rows)
```

## Export snippets

`COPY` writes the result to a file, here one JSON object per snippet for a test harness or a search index:

```sql
COPY (
  SELECT d.path, c.lang, c.content AS code
  FROM blocks c JOIN documents d ON d.id = c.document_id
  WHERE c.block_type = 'code' AND c.lang IN ('rust', 'sql')
  ORDER BY d.path, c.pre
) TO 'snippets.ndjson'
```

```text
┌──────┐
│ rows │
├──────┤
│ 3    │
└──────┘
(1 row)
```

## Blocks without a language

Fences without a language get no syntax highlighting and are easy to miss in reviews:

```sql
SELECT d.path, substring(c.content, 1, 40) AS starts_with
FROM blocks c JOIN documents d ON d.id = c.document_id
WHERE c.block_type = 'code' AND c.lang = ''
```

```text
┌───────────────────────────────┬───────────────────────────────────────┐
│ path                          │ starts_with                           │
├───────────────────────────────┼───────────────────────────────────────┤
│ handbook/runbooks/incident.md │ status: investigating impact: unknown │
└───────────────────────────────┴───────────────────────────────────────┘
(1 row)
```
