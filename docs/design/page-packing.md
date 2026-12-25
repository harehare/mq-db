# Design: packing documents into shared pages

Status: proposal. Nothing is implemented.

## Problem

Each document's blocks and each document's index take a page chain of their own, so a document costs at least two 8 KiB pages. 5,000 notes of 50 bytes (0.25 MB) make a 78.8 MB store.

## Measurements

Taken on 2026-12-25 on an Apple silicon Mac, warm cache. Sizes are computed from the blob lengths in real v9 stores; no packed store has been written.

| | 5,000 small notes (0.25 MB) | 5,000 medium documents (28 MB) |
| --- | --- | --- |
| Median blocks + index per document | 284 + 333 B | 8,918 + 9,894 B |
| Now | 78.8 MB | 158.7 MB |
| A: one chain per document | 39.7 MB | 119.7 MB |
| B: documents share pages | 3.6 MB | 92.4 MB |
| Query reading every block, now | 26 ms | 154 ms |
| Reading and checksumming the whole file, now | 7 ms | 12 ms |

The last row bounds what a smaller file can save with a warm cache: under 7 ms. **This is a size improvement, not a speed one.** A cold cache would gain more, which was not measured.

## Option A: one chain per document

Append the index to the block bytes and record where it starts. No new page type, and no page is shared, so vacuum, the integrity check and corruption behave as now. A small note still costs one page.

## Option B: documents share pages

A new page type holds records back to back. A record that does not fit continues on the next page of the chain. A catalog entry locates each record:

```text
BlobRef { page: u32, offset: u16, len: u32 }
```

- **Writing:** a writer keeps the last, unfilled page in memory and appends it before the catalog is written. A page is written once, as now, so shadow paging and the write-ahead log do not change.
- **Reading:** start at `page`, skip `offset`, take `len` bytes. Read-ahead already covers neighbouring records.
- **Updates:** only records of one commit share pages. A single upsert costs at least one page (two now) until `vacuum` packs the file again.

What changes beyond the reader and writer:

| Area | Change |
| --- | --- |
| Integrity check | It reports a page referenced twice. Shared pages need a check that record ranges do not overlap instead |
| Vacuum and auto-vacuum | A replaced document leaves dead bytes inside a live page, which counting unreachable pages misses. The policy needs the live bytes from the catalog |
| Corruption | One damaged page can lose about 13 small documents instead of one |
| Format | A new version. Older stores stay readable and are migrated before writing |
| Branch and merge | They read documents through catalog entries; to be confirmed by their tests |

Custom tables, vector indexes and the catalog keep their own chains.

## Steps for option B

1. `BlobRef` in the catalog and the read path, with golden files for both versions.
2. The packing writer for `save`, `vacuum`, ingest and reindex.
3. Integrity check and vacuum accounting.
4. Migration, format reference, and the crash and fuzz tests run against the new layout.

Stop after step 2 if the measured sizes are far from the table above.

## Recommendation

Do B if stores of many small notes matter. Otherwise leave the format alone: A saves half as much on small notes and costs a version bump all the same.

## Also observed

The index is larger than the blocks (47 MB against 43 MB for 28 MB of Markdown). Making it smaller is a separate change that would shrink large stores further.
