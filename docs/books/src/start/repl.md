# REPL

The interactive REPL runs SQL queries.

```bash
mq-db repl --db store.mq-db
```

```text
mq-db  (.help for commands  .quit to exit)

sql> SELECT content FROM blocks WHERE block_type = 'heading' LIMIT 3;
┌──────────────────┐
│ content          │
├──────────────────┤
│ Overview         │
│ Architecture     │
│ Query Engine     │
└──────────────────┘
(3 rows)
```

To run an [mq](https://github.com/harehare/mq) program, call the `mq()` function from SQL.

## Dot commands

| Command | Description |
| --- | --- |
| `.help` | List available commands |
| `.quit` | Exit the REPL |

Pass `--attach path.mq-db:alias` (repeatable) to mount other stores at startup, queryable as `alias.blocks`/`alias.documents`; see [ATTACH / DETACH](../reference/sql-ddl.md#attach--detach).
