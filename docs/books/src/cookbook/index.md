# Cookbook

<!-- verify: handbook -->

Recipes for everyday questions about a folder of Markdown: what is in it, what is broken, and how to change it. Each recipe is a single SQL statement you can copy and adapt.

- [Documentation health checks](doc-quality.md): skipped heading levels, empty sections, multiple H1s
- [Links](links.md): broken links, orphan pages, the most linked pages
- [Front matter](front-matter.md): tags, missing keys, ownership
- [Code blocks](code-blocks.md): languages, extracting snippets, exporting
- [Search](search.md): phrases, headings only, code, within a section, by front matter
- [Outline and structure](structure.md): table of contents, section sizes, anchors, task lists, tables
- [Inventory and statistics](inventory.md): counts, word counts, repeated blocks, owners, running totals

## The sample handbook

The recipes run against a small, made-up engineering handbook that ships with mq-db in [`docs/books/examples/handbook`](https://github.com/harehare/mq-db/tree/main/docs/books/examples/handbook). It has a few defects on purpose (a broken link, a skipped heading level, a page nobody links to), so the recipes have something to find.

```sql
SELECT path, title, tags, block_count FROM documents ORDER BY path
```

```text
┌───────────────────────────────┬──────────────────────┬────────────────────┬─────────────┐
│ path                          │ title                │ tags               │ block_count │
├───────────────────────────────┼──────────────────────┼────────────────────┼─────────────┤
│ handbook/api/auth.md          │ Authentication API   │ ["api","security"] │ 8           │
│ handbook/api/errors.md        │ Error codes          │ ["api"]            │ 15          │
│ handbook/architecture.md      │ Architecture         │ ["design"]         │ 14          │
│ handbook/glossary.md          │ Glossary             │ []                 │ 7           │
│ handbook/index.md             │ Engineering Handbook │ ["meta"]           │ 10          │
│ handbook/onboarding.md        │ Onboarding           │ ["people","setup"] │ 12          │
│ handbook/runbooks/deploy.md   │ Deploying            │ ["ops"]            │ 9           │
│ handbook/runbooks/incident.md │ Incident response    │ ["ops","security"] │ 9           │
└───────────────────────────────┴──────────────────────┴────────────────────┴─────────────┘
(8 rows)
```

To follow along, run each recipe from `docs/books/examples`:

```bash
cd docs/books/examples
mq-db sql --files 'handbook/**/*.md' "SELECT path, title FROM documents"
```

`--files` parses the matching files in memory, so there is nothing to build first. For a large or frequently queried tree, index it once with `mq-db index handbook/ --recursive` and pass `--db store.mq-db` instead.

The output shown under each recipe is the real output of that command. A test (`tests/book_examples.rs`) runs every recipe against the handbook and fails if the output in this book is out of date.
