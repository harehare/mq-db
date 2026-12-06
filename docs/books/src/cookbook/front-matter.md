# Front Matter

<!-- verify: handbook -->

YAML or TOML front matter is parsed at index time. On `documents`, `title` and `tags` have their own columns, `frontmatter_keys` lists the keys present, and `properties` holds every key; read one with `properties->>'key'`.

## Tag counts

`tags` is a JSON array; `UNNEST` gives one row per tag:

```sql
SELECT t.tag, count(*) AS docs
FROM documents d, UNNEST(d.tags) AS t(tag)
GROUP BY t.tag
ORDER BY docs DESC, t.tag
```

```text
┌──────────┬──────┐
│ tag      │ docs │
├──────────┼──────┤
│ api      │ 2    │
│ ops      │ 2    │
│ security │ 2    │
│ design   │ 1    │
│ meta     │ 1    │
│ people   │ 1    │
│ setup    │ 1    │
└──────────┴──────┘
(7 rows)
```

## Pages with a given tag

```sql
SELECT path, title
FROM documents d
WHERE EXISTS (SELECT 1 FROM UNNEST(d.tags) AS t(tag) WHERE t.tag = 'security')
ORDER BY path
```

```text
┌───────────────────────────────┬────────────────────┐
│ path                          │ title              │
├───────────────────────────────┼────────────────────┤
│ handbook/api/auth.md          │ Authentication API │
│ handbook/runbooks/incident.md │ Incident response  │
└───────────────────────────────┴────────────────────┘
(2 rows)
```

## Missing required keys

Say every page needs a `title` and an `owner`. List the pages that lack either:

```sql
SELECT d.path, r.key AS missing
FROM documents d, (VALUES ('title'), ('owner')) AS r(key)
WHERE NOT EXISTS (
  SELECT 1 FROM UNNEST(d.frontmatter_keys) AS k(key) WHERE k.key = r.key
)
ORDER BY d.path, missing
```

```text
┌───────────────────────────────┬─────────┐
│ path                          │ missing │
├───────────────────────────────┼─────────┤
│ handbook/glossary.md          │ owner   │
│ handbook/glossary.md          │ title   │
│ handbook/runbooks/incident.md │ owner   │
│ handbook/runbooks/incident.md │ title   │
└───────────────────────────────┴─────────┘
(4 rows)
```

`title` falls back to the first H1 when the front matter has none, so check `frontmatter_keys` rather than `title IS NULL`.

## Pages per owner

```sql
SELECT coalesce(properties->>'owner', '(none)') AS owner,
       count(*) AS pages,
       group_concat(path, ', ') AS paths
FROM documents
GROUP BY 1
ORDER BY pages DESC, owner
```

```text
┌────────────┬───────┬──────────────────────────────────────────────────────────────┐
│ owner      │ pages │ paths                                                        │
├────────────┼───────┼──────────────────────────────────────────────────────────────┤
│ platform   │ 4     │ handbook/api/auth.md, handbook/api/errors.md, handbook/arch… │
│ (none)     │ 2     │ handbook/glossary.md, handbook/runbooks/incident.md          │
│ people-ops │ 1     │ handbook/onboarding.md                                       │
│ sre        │ 1     │ handbook/runbooks/deploy.md                                  │
└────────────┴───────┴──────────────────────────────────────────────────────────────┘
(4 rows)
```

## Profile the metadata

`SUMMARIZE` gives a quick overview of any query, here the front matter fields:

```sql
SUMMARIZE SELECT title, properties->>'owner' AS owner, block_count FROM documents
```

```text
┌─────────────┬─────────────┬──────────────┬────────────┬────────┬──────┬──────────────┬───────┬────────────┬─────────────────┐
│ column_name │ column_type │ min          │ max        │ unique │ avg  │ top          │ count │ null_count │ null_percentage │
├─────────────┼─────────────┼──────────────┼────────────┼────────┼──────┼──────────────┼───────┼────────────┼─────────────────┤
│ title       │ text        │ Architecture │ Onboarding │ 8      │ NULL │ Architecture │ 8     │ 0          │ 0               │
│ owner       │ text        │ people-ops   │ sre        │ 3      │ NULL │ platform     │ 8     │ 2          │ 25              │
│ block_count │ integer     │ 7            │ 15         │ 7      │ 10.5 │ 9            │ 8     │ 0          │ 0               │
└─────────────┴─────────────┴──────────────┴────────────┴────────┴──────┴──────────────┴───────┴────────────┴─────────────────┘
(3 rows)
```
