---
title: Architecture
tags: [design]
owner: platform
---

# Architecture

The service is a single binary in front of a Postgres database.

## Components

### API server

Handles HTTP requests and validates tokens, see [Authentication API](api/auth.md).

```rust
fn main() {
    server::run("0.0.0.0:8080");
}
```

### Worker

Consumes jobs from the queue and writes results back.

```rust
loop {
    let job = queue.pop()?;
    job.run()?;
}
```

## Storage

All state lives in [Postgres](https://www.postgresql.org/docs/).

```sql
CREATE TABLE jobs (id BIGINT PRIMARY KEY, state TEXT NOT NULL);
```

## Open questions

