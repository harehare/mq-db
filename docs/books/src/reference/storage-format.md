# MQDB Storage Format

## Overview

`mq-db` persists documents in a page file of 8192-byte pages. This page describes format **v10**. Page 0 is the file header, pages 1 and 2 are the two superblocks, and every later page holds catalog data, document blocks, secondary indexes, custom-table rows, or overflow chunks.

```text
+-----------+-------------+-------------+--------------------------------------+
| Page 0    | Page 1      | Page 2      | Page 3 ...                           |
| FileHeader| Superblock A| Superblock B| Catalog / BlockData / Index / Tables |
+-----------+-------------+-------------+--------------------------------------+
```

The file uses shadow paging: a commit appends new pages and then publishes them by writing one superblock. Pages reachable from a committed superblock are not overwritten.

Multi-page values are stored as singly linked page chains using the `next_page` field in the page header.

### Versions

| Version | Change | Access by this release |
| ------- | ------ | ---------------------- |
| 8       | Shadow paging with two superblocks and generations | Read only |
| 9       | Segmented catalogs, table constraints, content keys stored as 64-bit hashes | Read only |
| 10      | Documents packed into shared record pages | Read and write |

A store in an older format has to be [migrated](../start/backup.md#migrating-old-stores) before it can be written. Stores before version 8 (mq-db 0.2.3 and older) are not supported: index the Markdown files again.

## Page Layout

Each page is exactly 8192 bytes.

### Page header (16 bytes)

| Offset | Size | Field       | Type     | Description                                                         |
| ------ | ---- | ----------- | -------- | -------------------------------------------------------------------- |
| 0      | 4    | `page_type` | `u32 LE` | `0=Free`, `1=FileHeader`, `2=Catalog`, `3=BlockData`, `4=Overflow`, `5=Index`, `6=TableData`, `7=TableDir`, `8=Superblock` (pages 1 and 2; older files used `7`), `9=Packed`, `10=JournalNote` |
| 4      | 4    | `checksum`  | `u32 LE` | Wrapping sum of all page bytes except bytes `4..8`                  |
| 8      | 4    | `page_id`   | `u32 LE` | Zero-based page index                                               |
| 12     | 4    | `next_page` | `u32 LE` | `0` means end of chain; otherwise next page index                   |

### Page body (8176 bytes)

| Offset | Size | Description           |
| ------ | ---- | ---------------------- |
| 16     | 8176 | Type-specific payload |

## File Header Page (page 0)

Page 0 always has `page_type = 1` and `page_id = 0`.

### File header body

| Offset in body | Size | Field                | Type         | Value                          |
| -------------- | ---- | --------------------- | ------------ | ------------------------------- |
| 0               | 4    | `magic`               | `u32 LE`     | `0x4D514442` (`"MQDB"`)         |
| 4               | 4    | `version`             | `u32 LE`     | `10` (readers also accept `4` to `9`) |
| 8               | 4    | `page_size`           | `u32 LE`     | `8192`                          |
| 12              | 4    | `num_pages`           | `u32 LE`     | Page count when the header was written |
| 16              | 4    | `catalog_start_page`  | `u32 LE`     | Always `1`                      |
| 20              | 8156 | `reserved`            | `[u8; 8156]` | All zero bytes                  |

A branch (see [`branch`](../start/cli.md#branch)) records its base in the reserved bytes:

| Offset in body | Size | Field    | Type     | Description |
| -------------- | ---- | -------- | -------- | ----------- |
| 20             | 4    | `magic`  |          | `"MQBR"` |
| 24             | 4    | `pages`  | `u32 LE` | Committed pages of the base at the branch point |
| 28             | 4    | `root`   | `u32 LE` | Catalog root of that commit |
| 32             | 8    | `digest` | `u64 LE` | Catalog fingerprint of that commit, checked on every open |
| 40             | 2    | `path_len` | `u16 LE` | Followed by the base's absolute path (UTF-8) |

Pages `3..pages` are read from the base. The branch file keeps pages 0 to 2 and then its own pages from page id `pages` on, closed up behind them: page id `n >= pages` is at file position `n - pages + 3`. A branch's superblocks are its own; the first is a copy of the base's newest one.

A commit does not rewrite page 0. `num_pages` stays at its initial value: readers take the page count from the file length, and the selected superblock's `committed_pages` bounds the committed data. `catalog_start_page` is not used.

## Superblocks and Generations (pages 1 and 2)

A superblock is the commit record. It has `page_type = 8`, `page_id` `1` (A) or `2` (B) and `next_page = 0`.

| Offset in body | Size | Field             | Type     | Description |
| -------------- | ---- | ----------------- | -------- | ----------- |
| 0              | 4    | `magic`           | `u32 LE` | `0x4D515342` (`"MQSB"`) |
| 4              | 8    | `generation`      | `u64 LE` | Commit number, starting at `1` |
| 12             | 4    | `catalog_root`    | `u32 LE` | First page of this commit's catalog |
| 16             | 4    | `committed_pages` | `u32 LE` | Pages in the file as of this commit |
| 20             | rest | `reserved`        |          | All zero bytes |

Each commit increments `generation`. Odd generations are written to superblock A and even ones to superblock B, so the previous commit's superblock is left untouched.

A superblock is valid if its checksum, `page_type`, `page_id`, `next_page` and `magic` are correct, `generation` is not `0`, and `3 <= catalog_root < committed_pages <= pages in the file`. The valid superblock with the highest generation is the current state. A torn superblock write therefore leaves the store at the previous generation. A store with no valid superblock cannot be opened. This selection checks only the superblocks: damage to a catalog page is reported as an error and does not fall back to the older generation.

## Journal Note

A commit that also replaces Markdown files (see [write-back](write-back.md)) first appends a page with `page_type = 10` that says where its undo journal is, so that the journal is found from any name of the store. The page comes after the pages of the commit and is not counted in `committed_pages`. It is cut off once the commit is done or undone, so it exists only during a write-back and after a crash in one, and is then the last page of the file.

| Offset in body | Size | Field       | Type     | Description |
| -------------- | ---- | ----------- | -------- | ----------- |
| 0              | 2    | `store_len` | `u16 LE` | Length of `store` |
| 2              | `store_len` | `store` | UTF-8  | Identity of the store file. In a copy of the file it does not match, and the note is ignored |
| after `store`  | 2    | `path_len`  | `u16 LE` | Length of `path` in bytes |
| after `path_len` | `path_len` | `path` |     | Absolute path of the journal: the bytes of the path on Unix, UTF-16 LE on Windows |

## Catalog Pages

The catalog starts at the current superblock's `catalog_root`. It is a chain of `Catalog` pages, and every commit appends a new root.

```text
superblock.catalog_root --> Catalog --> Catalog --> 0
```

### Inline and segmented layouts

With up to 64 documents the whole catalog is one chain, in the order given under [Catalog body format](#catalog-body-format).

With more than 64 documents , document entries are split into segments of 64, each in its own chain of `Catalog` pages. The root starts with a marker instead of the entry count:

| Order | Field                 | Type       | Description |
| ----- | --------------------- | ---------- | ----------- |
| 1     | `marker`              | `u32 LE`   | `0xFFFFFFFF` |
| 2     | `num_segments`        | `u32 LE`   | |
| 3     | `segment_first_pages` | `u32 LE` each | In document order |
| 4     | trailing sections     |            | Custom tables onward, as in the inline layout |

Each segment holds:

| Order | Field        | Type     | Description |
| ----- | ------------ | -------- | ----------- |
| 1     | `num_entries`| `u32 LE` | At most 64 |
| 2     | entries      |          | Document entries, encoded as in the inline layout |
| 3     | `num_hashes` | `u32 LE` | |
| 4     | hashes       |          | `document_id: u32`, `hash: u64` for the documents in this segment |

The root's content-hash section then holds only hashes that belong to no document entry.

A commit reuses a segment whose bytes match the previous segment at the same position, and appends only the changed segments and the new root. Removing a document shifts the entries after it, so every later segment is rewritten.

### Catalog body format

The catalog holds document entries, custom tables, content hashes, view definitions, the store's tokenizer, and vector indexes, in this order:

| Section         | Fields                                                                                          |
| ---------------- | ------------------------------------------------------------------------------------------------ |
| Document entries | `num_entries: u32`, then per entry: `document_id: u32`, `path_present: u8`, `path_len: u16` + `path` (only if present), `blocks: ref`, `num_blocks: u32`, `zone_map_len: u32` + `zone_map` bytes, `index: ref` |
| Custom tables    | `num_tables: u32`, then per table: `name_len: u16` + `name`, `num_columns: u16`, then per column `col_len: u16` + `col`, `first_row_page: u32`, `last_row_page: u32`, `num_rows: u32` |
| Content hashes   | `num_hashes: u32`, then per entry: `document_id: u32`, `hash: u64`                                |
| Views            | `num_views: u32`, then per view: `name_len: u16` + `name`, `sql_len: u16` + `sql`                |
| Tokenizer        | `tokenizer: u8` (`0=Word`, `1=Bigram`, `2=Trigram`)                                               |
| Vector indexes   | `num_indexes: u32`, then per index: `name`, `table`, `column` (each `len: u16` + bytes), `first_page: u32`, `table_rows: u32`. Only written when at least one index or constraint exists. |
| Constraints      | `num_tables: u32`, then per table: `name` (`len: u16` + bytes), the `NOT NULL` columns, `num_unique_groups: u16` and each group's columns. A column list is `len: u16` + `u16` positions. Only written when a table has a constraint, type, default or index. |
| Column types     | `num_tables: u32`, then per table: `name`, `num_columns: u16`, and a `u8` per column (`0` text, `1` integer, `2` real). `3` and `4`, an inferred integer and real, are read but no longer written. Only written when a table has a type, default or index. |
| Defaults         | `num_tables: u32`, then per table: `name`, `num_defaults: u16`, and per default the column's position (`u16`) and its SQL text (`len: u16` + bytes). Only written when a table has a default, or when a later section is. |
| Table indexes    | `num_tables: u32`, then per table: `name`, `num_indexes: u16`, and per index its name (`len: u16` + bytes) and columns (`len: u16` + `u16` positions). Only written when a table has an index, or when a later section is. |
| Next document    | `id: u32`, the id for the next new document. Only written when it is not one after the largest id, or when a later section is. |
| Unique indexes   | `num_tables: u32`, then per table: `name`, `num_indexes: u16`, and the name (`len: u16` + bytes) of each index that is `UNIQUE`. Only written when a table has such an index or an inferred type. |
| Inferred types   | `num_tables: u32`, then per table: `name` and the columns (`len: u16` + `u16` positions) whose numeric type `CREATE TABLE AS` inferred. Only written when a table has one. |

A `ref` says where bytes are stored: `page: u32`, then, unless `page` is `0` (nothing stored), `offset: u16` and `len: u32`. See [Record pages](#record-pages). Before v10 it is the `page: u32` alone, the first page of a chain that holds nothing else.

`index` is `0` when no secondary index is persisted for that document. Every trailing section (custom tables onward) is optional: a catalog blob written by an older `mq-db` version simply ends early, and readers default the missing sections to empty (tokenizer defaults to `Word`). A reader that predates a section stops before it, and drops it the next time it writes the catalog. A section that can be rebuilt, such as the vector indexes, can be added without a version bump; one that must survive, such as constraints, needs one. Inferred types need none: without them the columns act as declared `INTEGER` or `REAL` ones, and the stored text is unchanged.

### Vector index blob

Each vector index is one blob in its own page chain (an `Index` page followed by `Overflow` pages, like a document's secondary index), starting at `first_page`. The blob is `MQVI`, a format byte (`1`), then little-endian `dim`, `m`, `ef_construction`, `node_count`, `entry_point` (`0xFFFFFFFF` if empty) and `max_level` as `u32`s, the table row number of each node (`u32`), the unit-length vectors (`f32`, `dim` per node), and for each node its level count (`u8`) followed by, per level, a neighbour count (`u16`) and the neighbour node ids (`u32`). The blob is padded to a whole page; readers validate every count and id against the buffer before use.

`table_rows` is how many of the table's rows, counted from the first, the index covers. Rows appended since are not in it: `vector_search()` compares them one by one, and an `INSERT` that leaves too many of them (an eighth of the covered rows, at least 64 and at most 1024) writes a new index of all rows. An `UPDATE` of the indexed column or a `DELETE` removes the index. In files older than version 10, a table with any other number of rows means the index is stale and ignored.

## Record Pages

Each document has two records: its blocks, encoded and concatenated, and its secondary index. Records are written back to back into pages with `page_type = 9` (`Packed`), so that small documents share pages.

- A record starts `offset` bytes into the body of `page` and is `len` bytes long.
- A record that does not fit continues at the start of the body of the page's `next_page`.
- A commit never adds to a page that an earlier commit wrote, so each commit that changes a document takes at least one new page. [`vacuum`](../start/cli.md#vacuum) packs the records together again.
- A damaged page affects every document with a record on it.

```text
        +------------------------------------+    +----------------------+
 Packed | doc 1 blocks | doc 2 blocks | doc 3 | -> | 3, cont. | doc 4 ... |
        +------------------------------------+    +----------------------+
```

In v8 and v9, a document's blocks are a chain of their own starting with a `page_type = 3` (`BlockData`) page, and its index is one starting with a `page_type = 5` (`Index`) page. Continuation pages are `page_type = 4` (`Overflow`).

## Block Wire Format

Each block is encoded independently and concatenated without separators.

| Order | Field          | Type                 | Description                    |
| ----- | -------------- | --------------------- | -------------------------------- |
| 1     | `id`           | `u32 LE`              | Block ID                        |
| 2     | `document_id`  | `u32 LE`              | Owning document ID              |
| 3     | `block_type`   | `u8`                  | See mapping below                |
| 4     | `pre`          | `u32 LE`              | Interval-index left boundary     |
| 5     | `post`         | `u32 LE`              | Interval-index right boundary    |
| 6     | `span_present` | `u8`                  | `0` absent, `1` present          |
| 7     | `start_line`   | `u32 LE`              | Present only when span exists    |
| 8     | `start_col`    | `u32 LE`              | Present only when span exists    |
| 9     | `end_line`     | `u32 LE`              | Present only when span exists    |
| 10    | `end_col`      | `u32 LE`              | Present only when span exists    |
| 11    | `content_len`  | `u32 LE`              | UTF-8 byte length                |
| 12    | `content`      | `[u8 * content_len]`  | UTF-8 bytes                      |
| 13    | `num_props`    | `u16 LE`              | Number of properties             |
| 14    | `key_len`      | `u8`                  | Repeated per property            |
| 15    | `key`          | `[u8 * key_len]`      | UTF-8 property name              |
| 16    | `value`        | `PropertyValue`       | Encoded property value           |

### Block type mapping

| `u8` | BlockType        |
| ---- | ------------------ |
| 0    | `Heading`        |
| 1    | `Paragraph`      |
| 2    | `Code`           |
| 3    | `List`           |
| 4    | `TableCell`      |
| 5    | `TableRow`       |
| 6    | `TableAlign`     |
| 7    | `Blockquote`     |
| 8    | `HorizontalRule` |
| 9    | `Html`           |
| 10   | `Yaml`           |
| 11   | `Toml`           |
| 12   | `Math`           |
| 13   | `Definition`     |
| 14   | `Footnote`       |

## PropertyValue Encoding

Each property value starts with a one-byte type tag.

| Tag    | Variant  | Payload                                |
| ------ | -------- | ---------------------------------------- |
| `0x00` | `Null`   | none                                    |
| `0x01` | `String` | `u32 LE byte_len` + UTF-8 bytes          |
| `0x02` | `Int`    | `i64 LE`                                |
| `0x03` | `Float`  | `f64 LE`                                |
| `0x04` | `Bool`   | `u8` (`0` or `1`)                       |
| `0x05` | `Array`  | `u16 LE count` + encoded child values    |

Arrays are recursive: each element is another complete `PropertyValue`.

## Secondary Index

A document's secondary index (zone maps aside) is serialized separately from its blocks, as a record of its own.

- The encoded bytes are opaque to the page layer; only `DocumentIndex` interprets them.
- The content lookup is keyed by the 64-bit FNV-1a hash of the lowercased block content (`u64 LE`), not by the text. Queries recheck the matched blocks, so a collision cannot change a result.

## Table Data Pages

Custom-table rows (from `CREATE TABLE` / `INSERT INTO`) are split into segments of about 32 KiB (at most 256 rows), each in its own page chain. The catalog's `first_row_page` points at the table's segment directory; `last_row_page` is unused for such tables and repeats `first_row_page`.

- The directory chain starts with a `page_type = 7` (`TableDir`) page, continued by `Overflow` pages, and holds one `(first_page u32 LE, rows u32 LE)` pair per segment, in row order.
- A commit writes only the segments whose rows changed (the tail one for `INSERT`, the touched ones for `UPDATE`/`DELETE`) plus a new directory; the rest are referenced as they are.
- Older files, where `first_row_page` is a `TableData` page holding the whole table as one chain, are still read; the first write to such a table converts it.

- Each segment (or, in old files, the whole table) starts with a `page_type = 6` (`TableData`) page; continuation pages are `page_type = 4` (`Overflow`).
- Unlike block and index chains, table chains grow incrementally, one `INSERT` at a time, so a chunk does not always fill a full page body. Each table-data/overflow page therefore reserves its first 2 bytes for a `u16 LE` chunk length, followed by that many bytes of row data.
- Row data is a flat stream of `u32 LE`-length-prefixed UTF-8 cells. Decoding needs the table's row and column counts (from the catalog) since rows are not self-delimiting.

## ZoneMap Encoding

Zone maps are encoded independently and embedded as opaque bytes inside catalog entries.

| Order | Field                    | Type                                     |
| ----- | ------------------------- | ------------------------------------------ |
| 1     | `max_heading_depth`      | `u8`                                     |
| 2     | `num_heading_slugs`      | `u16 LE`                                 |
| 3     | `heading_slug` items     | `u16 LE len` + UTF-8 bytes               |
| 4     | `num_heading_contents`   | `u16 LE`                                 |
| 5     | `heading_content` items  | `u16 LE len` + UTF-8 bytes               |
| 6     | `num_code_langs`         | `u16 LE`                                 |
| 7     | `code_lang` items        | `u16 LE len` + UTF-8 bytes               |
| 8     | `num_frontmatter_keys`   | `u16 LE`                                 |
| 9     | `frontmatter_key` items  | `u16 LE len` + UTF-8 bytes               |
| 10    | `title_present`          | `u8`                                     |
| 11    | `title`                  | `u16 LE len` + UTF-8 bytes when present  |
| 12    | `num_tags`               | `u16 LE`                                 |
| 13    | `tag` items              | `u16 LE len` + UTF-8 bytes               |
| 14    | `num_frontmatter`        | `u16 LE`, optional (absent in older files) |
| 15    | `frontmatter` entries    | `u16 LE len` + key bytes, then a property value (same encoding as block properties) |

Sets are serialized as sorted UTF-8 strings, and front-matter entries sorted by key, for deterministic output.

## Checksum Algorithm

The checksum is a wrapping sum over every byte in the 8192-byte page, except the checksum field itself (`page[4..8]`).

Pseudo-code:

```text
checksum = 0u32
for i in 0..8192:
    if i in [4, 5, 6, 7]:
        continue
    checksum = checksum.wrapping_add(page[i] as u32)
```

Verification recomputes the checksum and compares it to the stored `checksum` field.

## Multi-Page Chains

Catalog payloads, vector indexes and table-row batches are stored as chains, as are document blocks and indexes before v10.

```text
+---------+      +---------+      +---------+
| page_id |----->| page_id |----->| page_id |
| next=42 |      | next=77 |      | next=0  |
+---------+      +---------+      +---------+
```

The body bytes of each page are concatenated in chain order to reconstruct the original serialized byte stream.

## Commit Procedure

A writer updates the store file in place:

1. Append the new record and table pages, then the new catalog segments and root.
2. `fsync` the file.
3. If the write-ahead log is enabled, append the commit record to it and make it durable.
4. Write the superblock for the next generation into its slot.
5. `fsync` the file.

A crash before step 4 completes leaves the previous superblock as the newest valid one. Pages appended by the unfinished commit are unreachable, although they still count toward the file size. With the write-ahead log enabled, a commit that reached the log is redone when the store is next opened for writing.

Writers hold an exclusive lock. Readers take none, and see either the old or the new generation.

Superseded pages are not reused, so the file grows until [`vacuum`](../start/cli.md#vacuum) rewrites it.

## Full Rewrite

`save()`, `vacuum` and migration build a new file instead of updating the old one:

1. Create `path.tmp` with a file header, two superblocks and an empty catalog (generation `1`).
2. Write every document's blocks, then every secondary index, every custom table and every vector index.
3. Commit the final catalog (generation `2`).
4. Rename `path.tmp` to `path` and `fsync` the directory.

The rename is atomic, so readers see either the old file or the complete new one. Generations restart in the new file.


## Write-ahead log (`<db>.wal`)

An optional sidecar, created by `mq-db wal enable`. It is a physical redo log: every page written to the store file is also appended here, and each commit ends with a commit record.

```
header   "MQDBWAL2" | timeline u64 | base_generation u64 | base_digest u64 | page_size u32 | crc32
record   kind u8 | len u32 | payload | crc32
  page   (1)  page_id u32 | 8192-byte page image
  commit (2)  generation u64 | unix_millis u64 | committed_pages u32 | catalog_root u32 |
              slot u32 | root_digest u64 | superblock page image
```

The commit record is made durable before the store file's superblock is written. `base_digest` (the file the log starts from) and `root_digest` (the file after the commit) fingerprint the catalog, including every segment of a segmented one, so a log is only continued for the file it was written for. Records after the last commit, or after the first record that fails its checksum, are ignored.
