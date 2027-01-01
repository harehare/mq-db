# HTTP Server

`mq-db serve` starts an HTTP server (built on [axum](https://github.com/tokio-rs/axum)) exposing SQL and mq query endpoints over the indexed store.

```bash
mq-db serve --db store.mq-db              # listens on 127.0.0.1:7878
mq-db serve --db store.mq-db --port 8080  # custom port
mq-db serve --db store.mq-db --host 0.0.0.0 --port 8080
```

## Securing the server

`--host 0.0.0.0` exposes the query endpoints beyond localhost. When doing so, secure the server with an API key or Basic auth, and consider TLS and a rate limit:

```bash
mq-db serve --db store.mq-db --host 0.0.0.0 \
  --api-key "$MQ_DB_API_KEY" \
  --rate-limit 20 \
  --timeout 10 \
  --tls-cert cert.pem --tls-key key.pem
```

| Option | Description |
| --- | --- |
| `--timeout <SECS>` | Return `408` if a request runs longer than this many seconds, and abort its statement. A statement is also aborted when the client disconnects. An aborted change leaves nothing behind; one already being applied runs to the end and is answered normally (env `MQ_DB_TIMEOUT`) |
| `--header-read-timeout <SECS>` | Close a connection that takes longer than this (default 30) to send its request headers, or stays idle this long between requests (env `MQ_DB_HEADER_READ_TIMEOUT`) |
| `--body-read-timeout <SECS>` | Return `408` if a request body takes longer than this (default 30) to arrive; a shorter `--timeout` applies instead (env `MQ_DB_BODY_READ_TIMEOUT`) |
| `--max-body-bytes <N>` | Return `413` for a request body larger than this (default 2097152, 2 MiB; env `MQ_DB_MAX_BODY_BYTES`) |
| `--max-connections <N>` | Keep at most this many connections open (default 512); further ones, health checks included, are closed immediately. Keep it below the process's open-file limit (env `MQ_DB_MAX_CONNECTIONS`) |
| `--max-concurrent-queries <N>` | Run at most this many `/sql` statements at once (default: unlimited). Others wait; the wait counts toward `--timeout` (env `MQ_DB_MAX_CONCURRENT_QUERIES`) |
| `--max-intermediate-rows <N>` | Fail a statement with `400` if a join, `UNNEST` or recursive CTE would produce more rows than this (default: unlimited; env `MQ_DB_MAX_INTERMEDIATE_ROWS`) |
| `--max-result-bytes <N>` | Fail a statement with `400` if it builds and holds more text than this, or if its result has more (default 268435456, 256 MiB; env `MQ_DB_MAX_RESULT_BYTES`). Applies to each statement, or to all the results of a transaction together, so bound the total with `--max-concurrent-queries` |
| `--rate-limit <N>` | Max requests per second per client IP (an IPv6 client counts by its /64); excess requests get `429`. Health probes are exempt. Behind a reverse proxy every client shares the proxy's IP, so this caps the server as a whole; limit individual clients at the proxy |
| `--allow-host <NAME>` | Host name that requests may use, besides `localhost` and IP addresses; any other gets `403`. Repeatable, or separated by commas. Without it, names are checked only on a loopback address without authentication (env `MQ_DB_ALLOW_HOST`) |
| `--api-key <KEY>` | Require `Api-Key: <KEY>` or `Authorization: Bearer <KEY>` (env `MQ_DB_API_KEY`) |
| `--read-api-key <KEY>` | A second key that can only read: it may query but never change data (SQL writes, `PUT`/`DELETE /documents` get `403`). Must differ from `--api-key` and needs it (env `MQ_DB_READ_API_KEY`) |
| `--keys-file <PATH>` | JSON file of keys, each with its own scopes (below). Reloaded on `SIGHUP`; a file that fails the checks leaves the working keys in place (env `MQ_DB_KEYS_FILE`) |
| `--basic-auth <USER:PASS>` | Require HTTP Basic auth; the password must not be empty (env `MQ_DB_BASIC_AUTH`) |
| `--tls-cert` / `--tls-key` | PEM certificate/key pair to serve over HTTPS instead of plain HTTP. Reloaded on SIGHUP (Unix); a pair that fails to load (including an invalid intermediate or more than one key) leaves the working one in place |
| `--tls-client-ca` | PEM file of CA certificates. Clients must present a certificate signed by one of them (mutual TLS). Requires `--tls-cert`; reloaded on SIGHUP, and removing a CA closes all open connections |
| `--attach <PATH:ALIAS>` | Mount another `.mq-db` store as `alias.<table>` at startup (repeatable; env `MQ_DB_ATTACH`, comma-separated) |
| `--doc-cache <N>` | Most documents a read-only server keeps in memory (env `MQ_DB_DOC_CACHE`, default `4096`). Documents are read from the store file when a query first needs them, so do not overwrite the file in place while serving. If the store holds more documents than this, every full scan reads from the file again; raise it to trade memory for speed |
| `--writable` | Allow `CREATE`/`DROP TABLE`, `INSERT`, `UPDATE`, `DELETE` on your own tables and keep the changes across restarts (env `MQ_DB_WRITABLE`). Without it the server is read-only and refuses these with `403`. A writable server holds the store's write lock, so no other process can write the same file |
| `--auto-vacuum` | Compact the store file after a write once it has doubled in size and is over 8 MiB (env `MQ_DB_AUTO_VACUUM`). Without it the file grows with every change until [`vacuum`](cli.md#vacuum) rewrites it. Skipped when a write-ahead log is enabled. Queries wait while it runs |
| `--watch <PATH>` | Keep the store in step with the Markdown files at `PATH` (a file or directory, repeatable), written the way it was given to `index`. Needs `--writable` |
| `--watch-recursive` | Also watch the subdirectories of `--watch` directories |
| `--watch-debounce-ms <MS>` | Quiet time after the last change before the store is updated (default `300`) |
| `--shutdown-timeout <SECS>` | On `SIGTERM`/`SIGINT`, stop accepting connections and wait this long (default 30) for running requests and store recovery; exit `1` if they do not finish |

Every option can also be set with an environment variable: `MQ_DB_DB`, `MQ_DB_HOST`, `MQ_DB_PORT`, `MQ_DB_TIMEOUT`, `MQ_DB_HEADER_READ_TIMEOUT`, `MQ_DB_BODY_READ_TIMEOUT`, `MQ_DB_MAX_BODY_BYTES`, `MQ_DB_MAX_CONNECTIONS`, `MQ_DB_MAX_CONCURRENT_QUERIES`, `MQ_DB_MAX_INTERMEDIATE_ROWS`, `MQ_DB_RATE_LIMIT`, `MQ_DB_SHUTDOWN_TIMEOUT`, `MQ_DB_TLS_CERT`, `MQ_DB_TLS_KEY`, `MQ_DB_TLS_CLIENT_CA`, `MQ_DB_API_KEY`, `MQ_DB_READ_API_KEY`, `MQ_DB_KEYS_FILE`, `MQ_DB_BASIC_AUTH`.

Over TLS with HTTP/2, `--header-read-timeout` only covers the time to the first request; an idle HTTP/2 connection is bounded by `--max-connections`. Neither timeout limits how slowly a client reads a response.

## Watching files

```bash
mq-db index docs/ -r -o store.mq-db
mq-db serve --writable --watch docs --watch-recursive
```

Instead of running `index` again, the server can follow the files itself. Once the store has loaded it compares the watched files with it, which catches up with edits made while it was down. After that each burst of file changes is one write: an edit replaces the document, a new file is added, a deleted file or directory is removed. Like `PUT /documents`, a write holds up no queries.

- Paths must be written as they were given to `index` (`docs`, not `./docs` or an absolute path), because stored documents are matched by path.
- Only documents under a `--watch` path are ever removed. Documents added through `PUT /documents` or `INSERT` are left alone.
- The server holds the store's write lock, so `index --watch` cannot run on the same file; use one or the other.
- If the operating system drops events, or a write fails, the watched files are compared again. A failed write also reopens the store like any other failed commit.

## Keys and scopes

`--api-key` may do everything. For anything narrower, make keys with `mq-db key new` and list them in a keys file:

```console
$ mq-db key new --id gateway --scopes read,write
{ "secret": "mqk_…", "entry": { "id": "gateway", "sha256": "…", "scopes": ["read", "write"] } }
```

The secret is shown once and not stored. Put `entry` in the file (`{"keys": [ … ]}`) and give the secret to the caller. The file holds only SHA-256 hashes, so reading it does not reveal a key.

| Scope | Allows |
|---|---|
| `read` | `POST /sql` for queries that change nothing |
| | `POST /sql/transaction` needs the scope of every statement in it |
| `write` | `INSERT`, `UPDATE`, `DELETE`. A statement that also reads rows, such as `UPDATE`, `DELETE` or an `INSERT` with a subquery, needs `read` too |
| `schema` | `CREATE`, `DROP`, `ALTER` and every other statement (anything not recognised counts as schema) |
| `documents` | `PUT` and `DELETE /documents` (`GET /documents` needs `read`) |
| `metrics` | `GET /metrics` and `/version`; with `read`, also `PRAGMA integrity_check` |

### Expiry

A key may have an `expires_at` time, in RFC 3339 and UTC. `mq-db key new --expires-in 90d` sets one.

```json
{ "id": "gateway", "sha256": "…", "scopes": ["read"], "expires_at": "2027-03-01T00:00:00Z" }
```

It is checked on every request, so the key stops working at that time without a restart or `SIGHUP`, and gets `401` like an unknown key. The server logs a warning when it first refuses the key, or when it loads one that has already expired. `--api-key` and `--read-api-key` never expire.

Scopes do not imply each other: a key that can `write` cannot `read` unless it also has `read`. A request missing a scope gets `403` naming it. Changes still need `--writable`. `--read-api-key` is a key with `read` and `metrics`.

Rotate without a restart: add the new key to the file, `kill -HUP` the server, move callers over, then remove the old entry and `SIGHUP` again. To end the overlap on a set date instead, give the old entry an `expires_at` when you add the new key. To revoke a key now, remove its entry and `SIGHUP`, then check the log: a file that fails the checks leaves the old keys working. The request log (`--log-format json`) carries each request's `key_id`, never the secret.

## Running under a supervisor

With `--port 0` the OS picks a free port. The first line on stdout is then a JSON object with the address actually bound (human-readable messages go to stderr):

```json
{"event":"listening","addr":"127.0.0.1:41233","tls":false}
```

`SIGTERM` stops the server cleanly: it stops accepting connections, lets running requests finish, releases the store and exits `0`.

The port is bound before the store is loaded, so liveness answers during a long recovery while every other request gets `503`. The listening line is printed once the server is ready.

If both `--api-key` and `--basic-auth` are set, either credential grants access. Keys are compared in constant time. Keys are stored and checked as plain SHA-256, which is safe only for long random values: use `mq-db key new` to make them. A `--api-key` or `--read-api-key` shorter than 16 characters prints a warning at startup. An empty key stops the server from starting. `--tls-cert` and `--tls-key` must be provided together. Binding to a non-loopback address without TLS, or without authentication, prints a warning at startup.

A change that a browser sends from another site's page (`Sec-Fetch-Site`) without a JSON body is refused with `403`.

A server on a loopback address without authentication answers only requests for `localhost` or an IP address, so a web page cannot reach it under its own name (DNS rebinding). If a proxy or container passes another `Host` on, name it with `--allow-host`.

## Endpoints

| Method | Path | Body | Description |
| --- | --- | --- | --- |
| `GET` | `/health` | (none) | `{"status":"ok","documents":<n>}` |
| `GET` | `/health/live` | (none) | `{"status":"live"}` while the process answers. No authentication |
| `GET` | `/health/ready` | (none) | `200 {"status":"ready"}`, or `503` with `"starting"` while the store loads (including recovery) `"recovering"` while the store is reopened after an unknown commit outcome, and `"draining"` once shutdown has begun. No authentication |
| `GET` | `/healthz`, `/readyz` | (none) | Aliases of `/health/live` and `/health/ready` |
| `GET` | `/version` | (none) | `{"version","store_format","store_bytes","documents"}` |
| `GET` | `/documents?path=notes/a.md` | (none) | Returns `{"path","document_id"}` and the document's version in the `ETag` header; `404` if there is none. Needs the `read` scope. Read the text itself with SQL |
| `PUT` | `/documents` | `{"path":"notes/a.md","content":"# …"}` | Add a Markdown document, or replace the one with that path (same `document_id`). `--writable` only. Returns `{"path","document_id","created"}` |
| `DELETE` | `/documents?path=notes/a.md` | (none) | Remove the document with that path; `404` if there is none. `--writable` only |
| `POST` | `/branches` | `{"name":"exp"}` | Create a [branch](cli.md#branch) of the served store beside its file, as `<store>.<name>.mq-db` (`main.mq-db` and `exp` give `main.exp.mq-db`), and return `{"name","file","generation"}`. The name is 1 to 64 letters, digits, `-` or `_` (`400` otherwise); `409` if it exists. Needs the `schema` scope and `--writable`. The server does not serve the branch: start another `serve --db` on its file |
| `POST` | `/branches/{name}/reset` | `?to_fork=true` (optional) | Discard the commits of a branch of the served store: back to the store's newest commit, or with `to_fork` to the commit the branch was cut from. Returns `{"name","to_fork","generation"}`. `404` if there is no such branch; fails while another process serves the branch. Needs the `schema` scope and `--writable` |
| `POST` | `/branches/{name}/merge` | none | Merge the branch into the served store by document path (see [`branch merge`](cli.md#branch-merge)) and return `{"name","added","changed","deleted","already_applied"}`. A conflict is a `409` with `conflicts: [{"path","reason"}]` and merges nothing. Needs the `schema` and `documents` scopes and `--writable`; the branch must not be served by another process |
| `GET` | `/metrics` | (none) | Prometheus text format; requires the API key like the query endpoints. See below |
| `POST` | `/sql` | `{"query":"SELECT …","params":[…]}` | Execute a SQL query, returns JSON rows. `params` is optional (see below) |
| `POST` | `/sql/transaction` | `{"statements":["…",{"query":"…","params":[…],"expect_rows":1}]}` | Apply several statements together or none of them, or read one version of the data with several queries. Changes need `--writable`. Returns `{"results":[…]}` |

`/sql` returns values with their JSON types (numbers, strings, booleans, `null`). It rejects with `403` any statement that reads or writes files on the server: `read_markdown()`, `read_csv()`, `read_json()`, `COPY ... TO 'file'` and `ATTACH`.

`path` is only a name inside the store: it must be relative, with no `..`, `.`, empty parts, backslashes or control characters (otherwise `400`). Nothing is written to the server's file system, and the change is durable when the request returns. Changes are one at a time and hold up no queries: a query that is already running goes on with the documents and tables it started with, and later ones see the change. Only an automatic vacuum after a change, and reopening the store after a failed commit, make queries wait. The first change after a start loads all documents, so it takes longer.

An `INSERT ... VALUES`, `UPDATE` or `DELETE` without a subquery, sent to `/sql` while another change runs, is written to disk together with the others that wait: many clients can then change data far faster than one. Each still succeeds or fails on its own, and is answered only once it is durable.

### Changing a document only if nobody else has

`GET`, and `PUT` in its response, give a document's version as an `ETag`. Send it back in `If-Match` with `PUT` or `DELETE`, and the change is made only if the document is still at that version; otherwise the answer is `412` and nothing changes.

```sh
curl -si 'http://127.0.0.1:7878/documents?path=notes/a.md' | grep -i etag
# etag: "7-3f1c9a5be0d27746"
curl -s -X PUT http://127.0.0.1:7878/documents \
  -H 'Content-Type: application/json' -H 'If-Match: "7-3f1c9a5be0d27746"' \
  -d '{"path":"notes/a.md","content":"# Edited"}'
```

Get the `ETag` before reading the text to edit, so that a change in between is noticed. `If-Match: *` asks only that the document exists, and `If-None-Match: *` that it does not, so `PUT` never replaces one. The version covers the text and the document itself: putting the same text back gives the same `ETag`, but deleting the document and creating it again gives another one. Naming an `ETag` in either header needs the `read` scope as well (`403` otherwise), as the answer tells whether it is the current one; `*` does not. A document that was stored without its hash has no `ETag`, and only `*` matches it.

### Parameters

Put `$1`, `$2`, … in `query` and send the values in `params`, instead of building the SQL by string concatenation:

```sh
curl -s http://127.0.0.1:7878/sql \
  -H 'Content-Type: application/json' \
  -d '{"query":"SELECT path FROM documents WHERE path = $1","params":["notes/a.md"]}'
```

A value is a string, number, boolean or `null`, and is never read as SQL. A placeholder stands for a value, so it cannot name a table or column. The number of `params` must match the placeholders used (`400` otherwise), and unknown request keys are refused, so a misspelt `params` is not silently ignored.

### Transactions

A `/sql` request is its own transaction, and `BEGIN` and `COMMIT` are refused. To change several things together, send the statements to `POST /sql/transaction`:

```bash
curl -s http://127.0.0.1:7878/sql/transaction \
  -H 'Content-Type: application/json' \
  -d '{"statements":["UPDATE accounts SET balance = 90 WHERE id = 1","UPDATE accounts SET balance = 110 WHERE id = 2"]}'
```

They run in order and see each other's changes. If all succeed, the changes are published at once and `results` holds one result per statement. If one fails, none is applied, and the response names it (`{"error": …, "statement": 2}`, counted from 1).

A statement that matches no rows is not a failure, so the ones after it still run. To make it one, give the number of rows it must change (`INSERT`, `UPDATE`, `DELETE`) or return (`SELECT`) as `expect_rows`. Any other number undoes the whole transaction, and the answer is `409` with the number of the statement. This lets a client change only what it has read:

```json
{"statements": [
  {"query": "UPDATE accounts SET balance = $1, version = version + 1 WHERE id = $2 AND version = $3",
   "params": [90, 1, 7], "expect_rows": 1}
]}
```

A statement that finds another session's transaction open is answered `503`, and can be sent again later.

Each array entry must be a single statement. If the commit fails after it may have reached the disk, the answer is `500` with "commit outcome unknown". The server then reopens the store before running any later statement, which settles whether it applied, so read the data back before retrying. Reopening also rewrites and syncs the commit it finds, so what you read back survives a power loss. If reopening fails, SQL is refused with `503`, readiness fails, and the server keeps retrying. A request holds 1 to 100 statements, and other changes wait while it runs; queries do not, and see its changes only once all are published. `ATTACH`, `DETACH`, `COPY`, `PRAGMA`, file functions and `PUT /documents` cannot be part of a transaction.

If every statement only reads, they all see the same version of the documents and tables. Such a request also works without `--writable`, and neither waits for changes nor holds them up.

### Large results

`POST /sql` returns a JSON array. With `Accept: application/x-ndjson` it returns one JSON object per line, sent in chunks:

```bash
curl -s http://127.0.0.1:7878/sql \
  -H 'Content-Type: application/json' -H 'Accept: application/x-ndjson' \
  -d '{"query":"SELECT id, content FROM blocks"}'
```

The query finishes before the first line is sent, so errors keep their status code and `{"error": …}` body, and every row is still held in memory while it is sent. `--timeout` covers the query, not the transfer.

## Logs and tracing

`--log-format json` (env `MQ_DB_LOG_FORMAT`) writes one JSON object per request to stderr:

```json
{"ts":"2026-12-06T09:05:03.042Z","level":"info","msg":"request","route":"sql","status":200,"duration_ms":12.345,"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","parent_span_id":"00f067aa0ba902b7"}
```

`trace_id` and `parent_span_id` come from the request's W3C `traceparent` header; they are left out when the header is missing or malformed. The SQL text, the request body and the client address are never logged. Server errors (5xx) are logged at `warn`.

A request refused by authentication (`401`) or for a missing scope (`403`) also has `reason`: `missing_credentials`, `invalid_credentials`, `expired_key` or `insufficient_scope`, the last with `missing_scope`. The response does not say why a `401` was refused, and the credential is never logged.

`--slow-query-ms <N>` (env `MQ_DB_SLOW_QUERY_MS`) additionally logs every `/sql` and `/sql/transaction` request that took at least N milliseconds, as a `warn` line with `"msg":"slow query"`, whatever `--log-format` is. Spans are not exported: the trace id is only carried into the log.

## Metrics

`GET /metrics` exposes request and store metrics. Labels are a fixed set (route, HTTP status, statement type and auth failure reason); SQL text, paths and client addresses are never used as labels.

| Metric | Type | Description |
| --- | --- | --- |
| `mqdb_requests_total{route,status}` | counter | Requests by route (`sql`, `documents`, `health`, `version`, `metrics`, `other`) and status, including those refused by auth or the rate limiter |
| `mqdb_auth_failures_total{reason}` | counter | Requests refused by authentication or for a missing scope; `reason` as in the request log. Requests the rate limiter refuses first are not counted |
| `mqdb_request_duration_seconds{route}` | histogram | Latency by route |
| `mqdb_query_duration_seconds{type,quantile}` | summary | SQL execution time by statement type (`select`, `insert`, `update`, `delete`, `create`, `drop`, `explain`, `show`, `other`), failed statements included. p50 and p95 cover the last 1024 of each type |
| `mqdb_zone_map_documents_checked_total`, `mqdb_zone_map_documents_pruned_total` | counter | Documents that scans with a `WHERE` clause tested against zone maps, and those skipped without being read. Only equality on `document_id` (or an `IN` list of ids), `lang`, `depth` or a heading's `content` can skip |
| `mqdb_doc_cache_hits_total`, `mqdb_doc_cache_misses_total` | counter | On-demand document cache of a read-only server: documents a statement needed that were already in memory, or had to be read. Each counts once per statement. Both stay `0` with `--writable`, which keeps every document in memory |
| `mqdb_fsync_duration_seconds` | summary (sum, count) | Time spent in `fsync` |
| `mqdb_wal_commit_duration_seconds` | summary (sum, count) | Time writing and syncing write-ahead log commits, their `fsync` included. `0` unless the log is enabled |
| `mqdb_inflight_requests` | gauge | Requests being handled now |
| `mqdb_documents`, `mqdb_store_bytes` | gauge | Documents in the store and the size of the store file |
| `mqdb_writable` | gauge | `1` when started with `--writable` |
| `mqdb_build_info{version,store_format}` | gauge | Always `1`; the labels carry the version |

Cache hit rate and mean fsync time over five minutes, in PromQL:

```promql
rate(mqdb_doc_cache_hits_total[5m]) / (rate(mqdb_doc_cache_hits_total[5m]) + rate(mqdb_doc_cache_misses_total[5m]))
rate(mqdb_fsync_duration_seconds_sum[5m]) / rate(mqdb_fsync_duration_seconds_count[5m])
```

`mq-db stats --format json` prints the same store figures (and block types and code languages) as one JSON object for scripts.

## Examples

```bash
# Health check
curl http://127.0.0.1:7878/health

# SQL via HTTP
curl -s -X POST http://127.0.0.1:7878/sql \
  -H 'Content-Type: application/json' \
  -d '{"query":"SELECT block_type, count(*) FROM blocks GROUP BY block_type"}'
```
