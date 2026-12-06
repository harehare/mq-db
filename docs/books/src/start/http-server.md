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
| `--timeout <SECS>` | Abort a request and return `408` if it runs longer than this many seconds |
| `--rate-limit <N>` | Max requests per second per client IP; excess requests get `429` |
| `--api-key <KEY>` | Require `Api-Key: <KEY>` or `Authorization: Bearer <KEY>` (env `MQ_DB_API_KEY`) |
| `--basic-auth <USER:PASS>` | Require HTTP Basic auth (env `MQ_DB_BASIC_AUTH`) |
| `--tls-cert` / `--tls-key` | PEM certificate/key pair to serve over HTTPS instead of plain HTTP |
| `--attach <PATH:ALIAS>` | Mount another `.mq-db` store as `alias.<table>` at startup (repeatable; env `MQ_DB_ATTACH`, comma-separated) |
| `--writable` | Allow `CREATE`/`DROP TABLE`, `INSERT`, `UPDATE`, `DELETE` on your own tables and keep the changes across restarts (env `MQ_DB_WRITABLE`). Without it the server is read-only and refuses these with `403`. A writable server holds the store's write lock, so no other process can write the same file |
| `--shutdown-timeout <SECS>` | On `SIGTERM`/`SIGINT`, stop accepting connections and wait this long (default 30) for running requests; exit `1` if they do not finish |

Every option can also be set with an environment variable: `MQ_DB_DB`, `MQ_DB_HOST`, `MQ_DB_PORT`, `MQ_DB_TIMEOUT`, `MQ_DB_RATE_LIMIT`, `MQ_DB_SHUTDOWN_TIMEOUT`, `MQ_DB_TLS_CERT`, `MQ_DB_TLS_KEY`, `MQ_DB_API_KEY`, `MQ_DB_BASIC_AUTH`.

## Running under a supervisor

With `--port 0` the OS picks a free port. The first line on stdout is then a JSON object with the address actually bound (human-readable messages go to stderr):

```json
{"event":"listening","addr":"127.0.0.1:41233","tls":false}
```

`SIGTERM` stops the server cleanly: it stops accepting connections, lets running requests finish, releases the store and exits `0`.

If both `--api-key` and `--basic-auth` are set, either credential grants access. `--tls-cert` and `--tls-key` must be provided together.

## Endpoints

| Method | Path | Body | Description |
| --- | --- | --- | --- |
| `GET` | `/health` | (none) | `{"status":"ok","documents":<n>}` |
| `GET` | `/health/live` | (none) | `{"status":"live"}` while the process answers. No authentication |
| `GET` | `/health/ready` | (none) | `200 {"status":"ready"}`, or `503 {"status":"draining"}` once shutdown has begun. No authentication |
| `GET` | `/version` | (none) | `{"version","store_format","store_bytes","documents"}` |
| `PUT` | `/documents` | `{"path":"notes/a.md","content":"# …"}` | Add a Markdown document, or replace the one with that path (same `document_id`). `--writable` only. Returns `{"path","document_id","created"}` |
| `DELETE` | `/documents?path=notes/a.md` | (none) | Remove the document with that path; `404` if there is none. `--writable` only |
| `GET` | `/metrics` | (none) | Prometheus text format; requires the API key like the query endpoints. See below |
| `POST` | `/sql` | `{"query":"SELECT …"}` | Execute a SQL query, returns JSON rows |
| `POST` | `/mq` | `{"code":".h1"}` | Evaluate an mq expression, returns `{"results":[…]}` |

`/sql` returns values with their JSON types (numbers, strings, booleans, `null`). It rejects with `403` any statement that reads or writes files on the server: `read_markdown()`, `read_csv()`, `read_json()`, `COPY ... TO 'file'` and `ATTACH`.

`path` is only a name inside the store: it must be relative, with no `..`, `.`, empty parts, backslashes or control characters (otherwise `400`). Nothing is written to the server's file system, and the change is durable when the request returns. Writes are one at a time; queries wait for the short write to finish.

## Metrics

`GET /metrics` exposes request and store metrics. Labels are a fixed set (route and HTTP status); SQL text, paths and client addresses are never used as labels.

| Metric | Type | Description |
| --- | --- | --- |
| `mqdb_requests_total{route,status}` | counter | Requests by route (`sql`, `mq`, `documents`, `health`, `version`, `metrics`, `other`) and status, including those refused by auth or the rate limiter |
| `mqdb_request_duration_seconds{route}` | histogram | Latency by route |
| `mqdb_inflight_requests` | gauge | Requests being handled now |
| `mqdb_documents`, `mqdb_store_bytes` | gauge | Documents in the store and the size of the store file |
| `mqdb_writable` | gauge | `1` when started with `--writable` |
| `mqdb_build_info{version,store_format}` | gauge | Always `1`; the labels carry the version |

`mq-db stats --format json` prints the same store figures (and block types and code languages) as one JSON object for scripts.

## Examples

```bash
# Health check
curl http://127.0.0.1:7878/health

# SQL via HTTP
curl -s -X POST http://127.0.0.1:7878/sql \
  -H 'Content-Type: application/json' \
  -d '{"query":"SELECT block_type, count(*) FROM blocks GROUP BY block_type"}'

# mq via HTTP
curl -s -X POST http://127.0.0.1:7878/mq \
  -H 'Content-Type: application/json' \
  -d '{"code":".h1"}'
```
