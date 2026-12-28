# Virtual Schema

The SQL engine exposes three virtual tables backed directly by the in-memory store; there is no separate schema to migrate.

```sql
SELECT id, path, title, tags FROM documents;

SELECT id, document_id, block_type, content, pre, post,
       depth, lang, properties FROM blocks;
```

## `documents`

| Column | Type | Description |
| --- | --- | --- |
| `id` | integer | Document ID (matches `blocks.document_id`) |
| `path` | text | Source file path, or `NULL` for in-memory-only documents |
| `title` | text | Front-matter / first-heading title, if any |
| `tags` | text | Front-matter tags, as a JSON array |
| `block_count` | integer | Number of blocks in the document |
| `max_heading_depth` | integer | Deepest heading level |
| `code_languages` | text | Code fence languages, as a sorted JSON array |
| `frontmatter_keys` | text | Top-level front-matter keys, as a sorted JSON array |
| `properties` | text | Top-level front-matter as a JSON object, readable without loading blocks |

```sql
SELECT path FROM documents
WHERE properties->>'owner' = 'alice';

-- `->` returns JSON text, `->>` returns a typed value; chain them for nesting
SELECT path FROM documents
WHERE CAST(properties->>'rank' AS INTEGER) >= 3;
```

## `links`

One row per link or image, including those inside lists, tables and block quotes.

| Column | Type | Description |
| --- | --- | --- |
| `document_id` | integer | Owning document ID |
| `block_id` | integer | `blocks.id` of the block containing the link |
| `kind` | text | `'link'`, `'image'`, `'ref'` (reference link) or `'image_ref'` |
| `url` | text | Destination URL, or the reference label for `ref`/`image_ref` |
| `text` | text | Link text, or image alt text |
| `title` | text | Link title, or empty |
| `target_document_id` | integer | `documents.id` the URL points at, or `NULL` |
| `target_anchor` | text | `blocks.anchor` of the heading the `#fragment` points at, or `NULL` |

A relative URL resolves against the folder of the linking document, and a bare `#fragment` against the document itself. Reference links resolve through their `[label]: url` definition. External URLs, URLs starting with `/` and files that are not indexed give `NULL`. A fragment matches a heading's GitHub-style slug.

```sql
-- Broken relative links: a missing document, or a missing heading
SELECT d.path, l.url
FROM links l JOIN documents d ON d.id = l.document_id
WHERE l.url NOT LIKE '%://%' AND l.url NOT LIKE 'mailto:%' AND l.url <> ''
  AND (l.target_document_id IS NULL OR (l.url LIKE '%#_%' AND l.target_anchor IS NULL))
```

```sql
-- Backlinks of each document
SELECT t.path, s.path AS linked_from
FROM links l
JOIN documents t ON t.id = l.target_document_id
JOIN documents s ON s.id = l.document_id
WHERE l.target_document_id <> l.document_id
```

```sql
-- Most linked-to URLs
SELECT url, COUNT(*) AS n FROM links WHERE kind = 'link' GROUP BY url ORDER BY n DESC;
```

## `blocks`

| Column | Type | Description |
| --- | --- | --- |
| `id` | integer | Block ID |
| `document_id` | integer | Owning document ID |
| `block_type` | text | `'heading'`, `'paragraph'`, `'code'`, `'list'`, `'blockquote'`, `'table_cell'`, `'table_row'`, `'table_align'`, `'yaml'`, `'toml'`, `'html'`, `'horizontal_rule'`, `'math'`, `'definition'`, `'footnote'` |
| `content` | text | The block's text without inline markup such as emphasis and links |
| `pre` | integer | Interval-index pre-order boundary |
| `post` | integer | Interval-index post-order boundary |
| `depth` | integer | Heading depth (`1`–`6`); `NULL`/`0` for non-headings |
| `lang` | text | Code fence language, when `block_type = 'code'` |
| `properties` | text | Remaining block-type-specific properties as JSON. `markdown` holds the text with its inline markup, only where it differs from `content`; for a definition, the whole `[label]: url` line |
| `content_hash` | text | 64 hex digits of SHA-256 over the block type, a NUL byte and the content. Equal for equal content wherever it appears, so it is a stable key for derived data such as embeddings |
| `anchor` | text | Location that survives edits elsewhere in the document: a heading is its slug path (`guide/install`, a repeated sibling gets `-2`), any other block is `<section path>::<type>:<n>` (`guide/install::code:1`). Unique within a document |
| `section_path` | text | JSON array of the headings the block is under, outermost first, a heading counting itself. Left out of `*`; name it to read it |

`section_path` finds everything in a section without `under()` and its subqueries:

```sql
SELECT block_type, content FROM blocks
WHERE array_contains(section_path, 'Architecture')
ORDER BY document_id, pre;
```

`id` is the block's position across the whole store, so it shifts when an earlier document gains or loses blocks. Key long-lived data on `(documents.path, anchor)` or on `content_hash` instead.

`pre`/`post` are the Nested-Set interval-index boundaries described in [Index Layers](index-layers.md); they encode heading hierarchy as a pure integer range, which is what the [`under()`](sql-functions.md) function operates on. They are numbered **per document**, so always pair `under()` with a `document_id` condition; otherwise the same `pre`/`post` range matches blocks in every other document.
