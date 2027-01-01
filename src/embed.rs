//! Embeddings from an OpenAI-compatible `/embeddings` endpoint, kept in a
//! custom table keyed by `blocks.content_hash`.

use crate::{DocumentStore, MqdbError, SqlEngine};
use std::time::Duration;

/// Where and how to compute embeddings.
#[derive(Clone)]
pub struct EmbedConfig {
    /// Base URL; `/embeddings` is appended.
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    /// Texts sent per request.
    pub batch_size: usize,
    /// Requests in flight at once.
    pub concurrency: usize,
    /// Directory of computed vectors keyed by (endpoint, model, dimensions,
    /// content hash), so a rebuilt table or store does not pay for them again.
    pub cache_dir: Option<std::path::PathBuf>,
    /// Forwarded as `dimensions` to models that support shortening.
    pub dimensions: Option<usize>,
    /// Drop every stored embedding first instead of refusing a model change.
    pub rebuild: bool,
    /// Base delay before a retry, doubled each time (milliseconds).
    pub retry_backoff_ms: u64,
    /// Limit for establishing a connection.
    pub connect_timeout: Duration,
    /// Limit for waiting for the response headers, and again for the body.
    pub read_timeout: Duration,
    /// Maintain an hnsw index on `embedding`. Table writes drop it, so it is
    /// rebuilt when missing.
    pub build_index: bool,
}

impl Default for EmbedConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://api.openai.com/v1".into(),
            model: "text-embedding-3-small".into(),
            api_key: None,
            batch_size: 64,
            concurrency: 4,
            cache_dir: None,
            dimensions: None,
            rebuild: false,
            retry_backoff_ms: 1000,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            build_index: true,
        }
    }
}

/// Keeps the API key and any credentials in the endpoint out of `{:?}`.
impl std::fmt::Debug for EmbedConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbedConfig")
            .field("endpoint", &redact_url(&self.endpoint))
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("batch_size", &self.batch_size)
            .field("concurrency", &self.concurrency)
            .field("cache_dir", &self.cache_dir)
            .field("dimensions", &self.dimensions)
            .field("rebuild", &self.rebuild)
            .field("retry_backoff_ms", &self.retry_backoff_ms)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("build_index", &self.build_index)
            .finish()
    }
}

/// What [`sync_embeddings`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EmbedReport {
    /// Embeddings computed and stored by this run.
    pub embedded: usize,
    /// Of `embedded`, the vectors that came from the cache rather than the API.
    pub cached: usize,
    /// Blocks that already had an embedding.
    pub up_to_date: usize,
    /// Stored embeddings dropped because no block has that hash any more.
    pub removed: usize,
    /// Whether the hnsw index was (re)built by this run.
    pub index_built: bool,
}

const MAX_ATTEMPTS: u32 = 3;

/// Longest `Retry-After` that is waited out.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Large batches of long vectors exceed ureq's 10 MB default.
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;

/// `url` without userinfo, query and fragment, which may hold secrets.
fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (format!("{s}://"), r),
        None => (String::new(), url),
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let start = match rest.rfind('@') {
        Some(at) if at > end => return format!("{scheme}***"),
        Some(at) => at + 1,
        None => 0,
    };
    format!("{scheme}{}", &rest[start..end])
}

/// Jittered exponential backoff, or `Retry-After` if longer.
fn retry_delay(base_ms: u64, attempt: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = base_ms.saturating_mul(1 << (attempt - 1));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let delay = Duration::from_millis(backoff.saturating_add(nanos % (backoff / 4 + 1)));
    retry_after.map_or(delay, |after| delay.max(after.min(MAX_RETRY_AFTER)))
}

/// Whether a request that got no usable response is worth repeating.
fn is_transient(e: &ureq::Error) -> bool {
    matches!(
        e,
        ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Protocol(_)
    )
}

/// Pending rows are written once they reach about this many bytes of SQL.
const FLUSH_BYTES: usize = 32 * 1024 * 1024;

/// A text batch is cut short of `batch_size` once it holds this many bytes.
/// Cached vectors read and written per group.
const CACHE_GROUP: usize = 512;

const MAX_BATCH_BYTES: usize = 512 * 1024;

fn new_agent(cfg: &EmbedConfig) -> ureq::Agent {
    ureq::Agent::config_builder()
        // Statuses are handled here to read `Retry-After`.
        .http_status_as_error(false)
        // A redirect could carry the API key to another host.
        .max_redirects(0)
        .timeout_connect(Some(cfg.connect_timeout))
        .timeout_recv_response(Some(cfg.read_timeout))
        .timeout_recv_body(Some(cfg.read_timeout))
        .build()
        .into()
}

/// Embeds `inputs` in one request; the result is in `inputs` order.
pub fn embed_batch(cfg: &EmbedConfig, inputs: &[String]) -> Result<Vec<Vec<f32>>, MqdbError> {
    embed_batch_with(&new_agent(cfg), cfg, inputs)
}

fn embed_batch_with(
    agent: &ureq::Agent,
    cfg: &EmbedConfig,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>, MqdbError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }

    let url = format!("{}/embeddings", cfg.endpoint.trim_end_matches('/'));
    let shown = redact_url(&url);
    // Transport errors can quote the URL, so scrub them too.
    let scrub = |e: &ureq::Error| {
        let text = e.to_string().replace(&url, &shown);

        match &cfg.api_key {
            Some(key) if !key.is_empty() => text.replace(key, "***"),
            _ => text,
        }
    };
    let mut body = serde_json::json!({ "model": cfg.model, "input": inputs });

    if let Some(d) = cfg.dimensions {
        body["dimensions"] = d.into();
    }

    let mut attempt = 1;

    loop {
        let mut req = agent.post(&url);

        if let Some(key) = &cfg.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }

        let mut retry_after = None;
        let (error, transient) = match req.send_json(&body) {
            Ok(mut resp) if resp.status().is_success() => {
                match resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESPONSE_BYTES)
                    .read_json::<serde_json::Value>()
                {
                    Ok(value) => return parse_embeddings(&value, inputs.len()),
                    Err(e) => (format!("invalid response: {}", scrub(&e)), is_transient(&e)),
                }
            }
            Ok(resp) => {
                let status = resp.status().as_u16();
                retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok())
                    .map(Duration::from_secs);
                (
                    format!("http status: {status}"),
                    matches!(status, 408 | 429 | 500..=599),
                )
            }
            Err(e) => (scrub(&e), is_transient(&e)),
        };
        if !transient || attempt == MAX_ATTEMPTS {
            return Err(MqdbError::Embed(format!(
                "request to {shown} failed after {attempt} attempt(s): {error}"
            )));
        }

        std::thread::sleep(retry_delay(cfg.retry_backoff_ms, attempt, retry_after));
        attempt += 1;
    }
}

/// Splits `texts` into runs of at most `max_count` texts and `MAX_BATCH_BYTES`
/// bytes (a single larger text goes alone).
fn batch_ranges(texts: &[&str], max_count: usize) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, 0);

    for (i, t) in texts.iter().enumerate() {
        if i > start && (i - start >= max_count || bytes + t.len() > MAX_BATCH_BYTES) {
            out.push(start..i);
            (start, bytes) = (i, 0);
        }

        bytes += t.len();
    }

    if start < texts.len() {
        out.push(start..texts.len());
    }

    out
}

/// Vectors on disk, one small file per (endpoint, model, dimensions, content
/// hash). The endpoint is only hashed, so credentials in it never reach a path.
struct VectorCache<'a> {
    dir: &'a std::path::Path,
    endpoint: &'a str,
    model: &'a str,
    dimensions: Option<usize>,
}

impl VectorCache<'_> {
    fn path(&self, content_hash: &str) -> std::path::PathBuf {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"mq-db-vector-cache-v2\0");
        h.update(self.endpoint.trim_end_matches('/').as_bytes());
        h.update([0]);
        h.update(self.model.as_bytes());
        h.update([0]);
        h.update(self.dimensions.map_or(0, |d| d + 1).to_le_bytes());
        h.update(content_hash.as_bytes());
        let name: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(&name[..2]).join(&name[2..])
    }

    /// Length of the cached vector, from the file size alone.
    fn len(&self, content_hash: &str) -> Option<usize> {
        let n = std::fs::metadata(self.path(content_hash)).ok()?.len() as usize;
        (n > 0 && n.is_multiple_of(4)).then_some(n / 4)
    }

    /// A damaged or mis-sized file counts as a miss.
    fn get(&self, content_hash: &str) -> Option<Vec<f32>> {
        let bytes = std::fs::read(self.path(content_hash)).ok()?;

        if bytes.is_empty() || bytes.len() % 4 != 0 {
            return None;
        }

        let v: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        match self.dimensions {
            Some(d) if d != v.len() => None,
            _ => v.iter().all(|x| x.is_finite()).then_some(v),
        }
    }

    /// Best effort: a cache that cannot be written only costs a later re-embed.
    fn put(&self, content_hash: &str, vector: &[f32]) {
        let path = self.path(content_hash);
        let Some(parent) = path.parent() else { return };

        if std::fs::create_dir_all(parent).is_err() {
            return;
        }

        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let bytes: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();

        if std::fs::write(&tmp, bytes).is_err() || std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Extracts `data[].embedding`, ordered by `data[].index`.
fn parse_embeddings(
    value: &serde_json::Value,
    expected: usize,
) -> Result<Vec<Vec<f32>>, MqdbError> {
    let data = value
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| MqdbError::Embed("response has no `data` array".into()))?;
    if data.len() != expected {
        return Err(MqdbError::Embed(format!(
            "sent {expected} texts but got {} embeddings",
            data.len()
        )));
    }

    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());

    for (pos, item) in data.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(|i| i.as_u64())
            .map_or(pos, |i| i as usize);
        let vec = item
            .get("embedding")
            .and_then(|e| e.as_array())
            .ok_or_else(|| MqdbError::Embed("embedding item has no `embedding` array".into()))?
            .iter()
            .map(|n| {
                n.as_f64()
                    .map(|f| f as f32)
                    .ok_or_else(|| MqdbError::Embed("embedding contains a non-number".into()))
            })
            .collect::<Result<Vec<f32>, _>>()?;
        indexed.push((index, vec));
    }

    indexed.sort_by_key(|(i, _)| *i);
    Ok(indexed.into_iter().map(|(_, v)| v).collect())
}

fn valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn vector_json(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}

/// Syncs `table` with the store's blocks: embeds new content, drops stale rows.
/// `progress` gets `(done, total)` per batch. Front matter and empty blocks are
/// skipped.
pub fn sync_embeddings(
    store: &DocumentStore,
    cfg: &EmbedConfig,
    table: &str,
    mut progress: impl FnMut(usize, usize),
) -> Result<EmbedReport, MqdbError> {
    if !valid_identifier(table) {
        return Err(MqdbError::Embed(format!("invalid table name '{table}'")));
    }

    if cfg.batch_size == 0 {
        return Err(MqdbError::Embed("batch size must be at least 1".into()));
    }

    if cfg.concurrency == 0 {
        return Err(MqdbError::Embed("concurrency must be at least 1".into()));
    }

    let engine = SqlEngine::new(store)?;
    let mut dims = prepare_table(&engine, cfg, table)?;
    let removed = delete_stale_rows(&engine, table)?;

    let total_blocks = engine
        .execute(
            "SELECT count(DISTINCT content_hash) FROM blocks \
             WHERE block_type NOT IN ('yaml', 'toml') AND content <> ''",
        )?
        .text_rows()[0][0]
        .parse::<usize>()
        .unwrap_or(0);
    let pending = engine.execute(&format!(
        "SELECT DISTINCT content_hash, content FROM blocks \
         WHERE block_type NOT IN ('yaml', 'toml') AND content <> '' \
         AND content_hash NOT IN (SELECT content_hash FROM {table})"
    ))?;
    let todo = pending.text_rows();
    let mut report = EmbedReport {
        embedded: 0,
        up_to_date: total_blocks.saturating_sub(todo.len()),
        removed,
        cached: 0,
        index_built: false,
    };

    let mut rows = RowBuffer::new(&engine, table, &cfg.model);
    let cache = cfg.cache_dir.as_deref().map(|dir| VectorCache {
        dir,
        endpoint: &cfg.endpoint,
        model: &cfg.model,
        dimensions: cfg.dimensions,
    });
    let mut failure = None;
    // Rows to write: (hash, vector).
    let mut ready: Vec<(&str, Vec<f32>)> = Vec::new();
    let mut missing: Vec<&[String]> = Vec::new();
    let mut store_rows = |ready: &mut Vec<(&str, Vec<f32>)>, rows: &mut RowBuffer<'_, '_>| {
        for (hash, v) in ready.drain(..) {
            rows.push(hash, &v)?;
            report.embedded += 1;
        }

        progress(report.embedded, todo.len());
        Ok::<_, MqdbError>(())
    };

    // Cached vectors are used only if they agree on one length. With no length
    // known yet and cached sizes in conflict, none is used: the endpoint then
    // decides, and its responses are checked like any other.
    let mut use_cache = cache.is_some();

    if let (Some(c), None) = (&cache, dims) {
        let mut lens = todo.iter().filter_map(|r| c.len(&r[0]));

        if let Some(first) = lens.next() {
            use_cache = lens.all(|l| l == first);
        }
    }

    let mut cached = 0usize;

    for row in &todo {
        let hit = cache
            .as_ref()
            .filter(|_| use_cache)
            .and_then(|c| c.get(&row[0]))
            .filter(|v| dims.is_none_or(|d| d == v.len()));
        match hit {
            Some(v) => {
                dims.get_or_insert(v.len());
                ready.push((&row[0], v));
                cached += 1;
                // Bounded groups keep memory flat on a warm rebuild.
                if ready.len() >= CACHE_GROUP {
                    store_rows(&mut ready, &mut rows)?;
                }
            }
            None => missing.push(row),
        }
    }

    store_rows(&mut ready, &mut rows)?;
    report.cached = cached;

    let agent = new_agent(cfg);
    let texts: Vec<&str> = missing.iter().map(|r| r[1].as_str()).collect();
    let ranges = batch_ranges(&texts, cfg.batch_size);
    // At most `concurrency` requests run at once; their results are stored in
    // order, and nothing new starts after a failure.
    for wave in ranges.chunks(cfg.concurrency) {
        let results = embed_wave(&agent, cfg, &texts, wave);
        // Finished batches are kept even when another in the wave failed.
        for (range, result) in wave.iter().zip(results) {
            let vectors = match result {
                Ok(v) => v,
                Err(e) => {
                    failure.get_or_insert(e);
                    continue;
                }
            };
            if dims.is_none() {
                dims = vectors.first().map(Vec::len);
            }

            if let Some(want) = dims
                && let Some(bad) = vectors.iter().find(|v| v.len() != want)
            {
                failure.get_or_insert(MqdbError::Embed(format!(
                    "the model returned {} dimensions but table '{table}' holds {want}; \
                     use --rebuild to replace them or pass --dimensions {want}",
                    bad.len()
                )));
                continue;
            }
            for (row, v) in missing[range.clone()].iter().zip(vectors) {
                if let Some(c) = &cache {
                    c.put(&row[0], &v);
                }

                ready.push((&row[0], v));
            }

            store_rows(&mut ready, &mut rows)?;
        }

        if failure.is_some() {
            break;
        }
    }

    // Before reporting a failure, to keep paid-for work.
    rows.flush()?;

    if let Some(e) = failure {
        return Err(e);
    }

    if cfg.build_index {
        report.index_built = build_missing_index(store, &engine, table)?;
    }

    Ok(report)
}

fn prepare_table(
    engine: &SqlEngine<'_>,
    cfg: &EmbedConfig,
    table: &str,
) -> Result<Option<usize>, MqdbError> {
    engine.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {table} (content_hash TEXT, embedding TEXT, model TEXT)"
    ))?;

    if cfg.rebuild {
        engine.execute(&format!("DELETE FROM {table}"))?;
    } else {
        let models = engine.execute(&format!("SELECT DISTINCT model FROM {table}"))?;

        if let Some(other) = models.text_rows().iter().find(|r| r[0] != cfg.model) {
            return Err(MqdbError::Embed(format!(
                "table '{table}' holds embeddings from model '{}', not '{}'; \
                 use --rebuild to replace them or a different --table",
                other[0], cfg.model
            )));
        }
    }

    // Vectors of different lengths cannot share an index or be compared.
    let dims = engine
        .execute(&format!("SELECT embedding FROM {table} LIMIT 1"))?
        .text_rows()
        .first()
        .and_then(|r| crate::vector::parse_vector_text(&r[0]))
        .map(|v| v.len());
    // Checked up front: with nothing new to embed, no response would reveal it.
    if let (Some(have), Some(want)) = (dims, cfg.dimensions)
        && have != want
    {
        return Err(MqdbError::Embed(format!(
            "table '{table}' holds {have}-dimensional embeddings, not {want}; \
             use --rebuild to replace them or a different --table"
        )));
    }

    Ok(dims)
}

fn delete_stale_rows(engine: &SqlEngine<'_>, table: &str) -> Result<usize, MqdbError> {
    Ok(engine
        .execute(&format!(
            "DELETE FROM {table} WHERE content_hash NOT IN (SELECT content_hash FROM blocks)"
        ))?
        .text_rows()
        .first()
        .and_then(|r| r.first())
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0))
}

// Each INSERT leaves dead pages until `vacuum`, so rows are gathered into few
// large ones.
struct RowBuffer<'e, 's> {
    engine: &'e SqlEngine<'s>,
    table: &'e str,
    model: &'e str,
    tuples: Vec<String>,
    bytes: usize,
}

impl<'e, 's> RowBuffer<'e, 's> {
    fn new(engine: &'e SqlEngine<'s>, table: &'e str, model: &'e str) -> Self {
        Self {
            engine,
            table,
            model,
            tuples: Vec::new(),
            bytes: 0,
        }
    }

    fn push(&mut self, hash: &str, vector: &[f32]) -> Result<(), MqdbError> {
        let tuple = format!(
            "({}, {}, {})",
            sql_quote(hash),
            sql_quote(&vector_json(vector)),
            sql_quote(self.model)
        );
        self.bytes += tuple.len();
        self.tuples.push(tuple);

        if self.bytes >= FLUSH_BYTES {
            self.flush()?;
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), MqdbError> {
        if self.tuples.is_empty() {
            return Ok(());
        }

        self.engine.execute(&format!(
            "INSERT INTO {} (content_hash, embedding, model) VALUES {}",
            self.table,
            self.tuples.join(", ")
        ))?;
        self.tuples.clear();
        self.bytes = 0;
        Ok(())
    }
}

fn embed_wave(
    agent: &ureq::Agent,
    cfg: &EmbedConfig,
    texts: &[&str],
    wave: &[std::ops::Range<usize>],
) -> Vec<Result<Vec<Vec<f32>>, MqdbError>> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = wave
            .iter()
            .map(|range| {
                let inputs: Vec<String> = texts[range.clone()]
                    .iter()
                    .map(|t| (*t).to_string())
                    .collect();
                scope.spawn(move || embed_batch_with(agent, cfg, &inputs))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(MqdbError::Embed("embedding worker panicked".into())))
            })
            .collect()
    })
}

fn build_missing_index(
    store: &DocumentStore,
    engine: &SqlEngine<'_>,
    table: &str,
) -> Result<bool, MqdbError> {
    if store.find_vector_index(table, "embedding").is_some() {
        return Ok(false);
    }

    let has_rows = engine
        .execute(&format!("SELECT count(*) FROM {table}"))?
        .text_rows()[0][0]
        != "0";

    if has_rows {
        let index = format!("{table}_hnsw");
        engine.execute(&format!("DROP INDEX IF EXISTS {index}"))?;
        engine.execute(&format!(
            "CREATE INDEX {index} ON {table} USING hnsw (embedding)"
        ))?;
    }

    Ok(has_rows)
}

/// The `limit` blocks most similar to `query`. Uses the table's recorded model;
/// `cfg.model` is only a fallback.
pub fn semantic_hits(
    store: &DocumentStore,
    cfg: &EmbedConfig,
    table: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<crate::search::FindHit>, MqdbError> {
    let engine = SqlEngine::new(store)?;
    let vector = embed_query(&engine, cfg, table, query)?;

    // Blocks can share an embedding, so widen until `limit` blocks come back.
    let total = engine
        .execute(&format!("SELECT count(*) FROM {table}"))?
        .text_rows()[0][0]
        .parse::<usize>()
        .unwrap_or(0);
    let max_k = total.clamp(1, 100_000);
    let mut k = limit.clamp(1, max_k);
    let rows = loop {
        let out = engine.execute(&format!(
            "SELECT d.path, b.block_type, b.content, v.score \
             FROM vector_search('{table}', 'embedding', {}, {k}) v \
             JOIN blocks b ON b.content_hash = v.content_hash \
             JOIN documents d ON d.id = b.document_id \
             ORDER BY v.score DESC, d.path ASC LIMIT {limit}",
            sql_quote(&vector_json(&vector))
        ))?;
        if out.text_rows().len() >= limit || k >= max_k {
            break out.text_rows();
        }

        k = k.saturating_mul(4).min(max_k);
    };
    Ok(crate::search::hits_from(rows))
}

/// Like [`semantic_hits`], but merged with the BM25 ranking by `hybrid_search()`.
pub fn hybrid_hits(
    store: &DocumentStore,
    cfg: &EmbedConfig,
    table: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<crate::search::FindHit>, MqdbError> {
    let engine = SqlEngine::new(store)?;
    let vector = embed_query(&engine, cfg, table, query)?;
    let out = engine.execute(&format!(
        "SELECT d.path, h.block_type, h.content, h.score \
         FROM hybrid_search('{table}', {}, {}, {}) h \
         JOIN documents d ON d.id = h.document_id \
         ORDER BY h.score DESC, d.path ASC LIMIT {limit}",
        sql_quote(query),
        sql_quote(&vector_json(&vector)),
        limit.clamp(1, 100_000)
    ))?;

    Ok(crate::search::hits_from(out.text_rows()))
}

/// The embedding of `query` under the model that filled `table`.
fn embed_query(
    engine: &SqlEngine,
    cfg: &EmbedConfig,
    table: &str,
    query: &str,
) -> Result<Vec<f32>, MqdbError> {
    if !valid_identifier(table) {
        return Err(MqdbError::Embed(format!("invalid table name '{table}'")));
    }

    let models = engine
        .execute(&format!("SELECT DISTINCT model FROM {table}"))
        .map_err(|_| {
            MqdbError::Embed(format!(
                "table '{table}' does not exist; run `mq-db embed` first"
            ))
        })?
        .text_rows();
    let model = match models.as_slice() {
        [] => {
            return Err(MqdbError::Embed(format!(
                "table '{table}' has no embeddings; run `mq-db embed` first"
            )));
        }
        [one] => one[0].clone(),
        _ => {
            return Err(MqdbError::Embed(format!(
                "table '{table}' mixes embeddings from several models; run `mq-db embed --rebuild`"
            )));
        }
    };
    let stored_dims = engine
        .execute(&format!("SELECT embedding FROM {table} LIMIT 1"))?
        .text_rows()
        .first()
        .and_then(|r| crate::vector::parse_vector_text(&r[0]))
        .map(|v| v.len());

    let query_cfg = EmbedConfig {
        model,
        ..cfg.clone()
    };
    let vector = embed_batch(&query_cfg, &[query.to_string()])?
        .pop()
        .ok_or_else(|| MqdbError::Embed("the API returned no embedding for the query".into()))?;
    if let Some(dims) = stored_dims
        && dims != vector.len()
    {
        return Err(MqdbError::Embed(format!(
            "the query embedding has {} dimensions but the stored ones have {dims}; \
             pass --dimensions {dims} if the model supports it",
            vector.len()
        )));
    }

    Ok(vector)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Serves one `/embeddings` response per request: a 3-dim vector whose
    /// first component is the text's length, so tests can tell inputs apart.
    fn mock_server() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        mock_server_failing_after(usize::MAX)
    }

    /// Like [`mock_server`] but answers 500 to every request after the first
    /// `ok_requests`.
    fn mock_server_failing_after(
        ok_requests: usize,
    ) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let body = read_request(&mut stream);
                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let inputs = req["input"].as_array().cloned().unwrap_or_default();
                // Reply in reverse order, with `index`, to exercise re-ordering.
                let data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(i, t)| {
                        serde_json::json!({
                            "index": i,
                            "embedding": [t.as_str().unwrap().len() as f64, 0.5, -1.0]
                        })
                    })
                    .collect();
                let served = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(req);
                    seen.len()
                };
                if served > ok_requests {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                let payload = serde_json::json!({ "data": data }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
            }
        });
        (format!("http://{addr}/v1"), requests)
    }

    /// Reads one request and returns its body.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(split) = text.find("\r\n\r\n") {
                let len = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if buf.len() >= split + 4 + len || n == 0 {
                    break text[split + 4..].to_string();
                }
            } else if n == 0 {
                break String::new();
            }
        }
    }

    /// Answers the n-th request with `statuses[n]`, repeating the last one, and
    /// counts the requests. 200 carries one embedding.
    fn status_server(statuses: &'static [u16]) -> (String, Arc<Mutex<usize>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(Mutex::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                read_request(&mut stream);
                let status = {
                    let mut seen = seen.lock().unwrap();
                    *seen += 1;
                    statuses[(*seen - 1).min(statuses.len() - 1)]
                };
                let payload = r#"{"data":[{"index":0,"embedding":[1.0]}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });
        (format!("http://{addr}/v1"), count)
    }

    #[test]
    fn retries_rate_limits_and_server_errors() {
        let (endpoint, count) = status_server(&[429, 503, 200]);
        assert!(embed_batch(&cfg(endpoint), &["a".into()]).is_ok());
        assert_eq!(*count.lock().unwrap(), 3);
    }

    #[test]
    fn does_not_retry_client_errors() {
        for statuses in [&[400], &[401]] {
            let (endpoint, count) = status_server(statuses);
            let err = embed_batch(&cfg(endpoint), &["a".into()]).unwrap_err();
            assert!(err.to_string().contains("after 1 attempt"), "{err}");
            assert_eq!(*count.lock().unwrap(), 1);
        }
    }

    #[test]
    fn a_silent_server_times_out() {
        // Connections are queued by the OS but never answered.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = cfg(format!("http://{}/v1", listener.local_addr().unwrap()));
        c.read_timeout = Duration::from_millis(100);
        let err = embed_batch(&c, &["a".into()]).unwrap_err();
        assert!(err.to_string().contains("after 3 attempt"), "{err}");
    }

    #[test]
    fn retry_delay_backs_off_and_honours_retry_after() {
        let within = |d: Duration, ms: u64| (ms..=ms + ms / 4).contains(&(d.as_millis() as u64));
        assert!(within(retry_delay(1000, 1, None), 1000));
        assert!(within(retry_delay(1000, 2, None), 2000));
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(retry_delay(1, 1, secs(5)), Duration::from_secs(5));
        assert_eq!(retry_delay(1, 1, secs(3600)), MAX_RETRY_AFTER);
    }

    #[test]
    fn secrets_stay_out_of_errors_and_debug_output() {
        assert_eq!(redact_url("https://u:p@h/v1?key=s#f"), "https://h/v1");
        assert_eq!(redact_url("https://h/v1?key=a@b"), "https://***");
        assert_eq!(redact_url("u:p@h/v1"), "h/v1");

        let (endpoint, _) = status_server(&[401]);
        let mut c = cfg(endpoint.replace("http://", "http://user:hunter2@"));
        c.api_key = Some("sk-secret".into());
        let err = embed_batch(&c, &["a".into()]).unwrap_err().to_string();
        let debug = format!("{c:?}");
        for text in [&err, &debug] {
            assert!(!text.contains("hunter2"), "{text}");
            assert!(!text.contains("sk-secret"), "{text}");
        }
    }

    #[test]
    fn transport_errors_do_not_quote_endpoint_secrets() {
        for endpoint in [
            "ftp://user:hunter2@host/v1",
            "//user:hunter2@host/v1",
            "http://user:hunter2@bad host/v1",
            "http://127.0.0.1:1/v1?key=hunter2",
        ] {
            let mut c = cfg(endpoint.into());
            c.api_key = Some("sk-secret".into());
            let err = embed_batch(&c, &["a".into()]).unwrap_err().to_string();
            assert!(!err.contains("hunter2"), "{err}");
            assert!(!err.contains("sk-secret"), "{err}");
        }
    }

    #[test]
    fn sync_rejects_changed_dimensions_even_with_nothing_to_embed() {
        let (endpoint, requests) = mock_server();
        let store = store_with(&["# T\n\nbody\n"]);
        let mut c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        requests.lock().unwrap().clear();

        c.dimensions = Some(2);
        let err = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("--rebuild"), "{err}");
        assert!(requests.lock().unwrap().is_empty());

        c.dimensions = Some(3);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
    }

    fn cfg(endpoint: String) -> EmbedConfig {
        EmbedConfig {
            endpoint,
            model: "test-model".into(),
            batch_size: 2,
            retry_backoff_ms: 1,
            ..EmbedConfig::default()
        }
    }

    fn store_with(docs: &[&str]) -> DocumentStore {
        let mut store = DocumentStore::new();
        for d in docs {
            store.add_str(d).unwrap();
        }
        store
    }

    #[test]
    fn parse_orders_by_index_and_validates() {
        let v = serde_json::json!({"data": [
            {"index": 1, "embedding": [2.0]},
            {"index": 0, "embedding": [1.0]},
        ]});
        assert_eq!(parse_embeddings(&v, 2).unwrap(), vec![vec![1.0], vec![2.0]]);
        assert!(parse_embeddings(&v, 3).is_err());
        assert!(parse_embeddings(&serde_json::json!({}), 1).is_err());
        assert!(parse_embeddings(&serde_json::json!({"data": [{"embedding": ["x"]}]}), 1).is_err());
    }

    #[test]
    fn quoting_and_identifiers() {
        assert_eq!(sql_quote("it's"), "'it''s'");
        assert!(valid_identifier("emb_2"));
        assert!(!valid_identifier("emb; DROP"));
        assert!(!valid_identifier("1emb"));
        assert!(!valid_identifier(""));
    }

    #[test]
    fn embed_batch_sends_model_dimensions_and_auth() {
        let (endpoint, requests) = mock_server();
        let mut c = cfg(endpoint);
        c.dimensions = Some(3);
        c.api_key = Some("k".into());
        let out = embed_batch(&c, &["ab".into(), "abcd".into()]).unwrap();
        assert_eq!(out[0][0], 2.0);
        assert_eq!(out[1][0], 4.0);
        let req = requests.lock().unwrap()[0].clone();
        assert_eq!(req["model"], "test-model");
        assert_eq!(req["dimensions"], 3);
    }

    #[test]
    fn sync_embeds_only_missing_blocks_and_drops_orphans() {
        let (endpoint, requests) = mock_server();
        let store = store_with(&["# Title\n\nHello\n\nWorld\n"]);
        let c = cfg(endpoint);

        let first = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(first.embedded, 3); // heading + 2 paragraphs
        assert_eq!(first.up_to_date, 0);
        assert!(first.index_built);
        assert_eq!(requests.lock().unwrap().len(), 2); // batch size 2

        let again = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(
            again,
            EmbedReport {
                embedded: 0,
                cached: 0,
                up_to_date: 3,
                removed: 0,
                index_built: false
            }
        );
        assert_eq!(requests.lock().unwrap().len(), 2, "no new requests");

        // Same content under a different document: shares the embedding.
        let engine = SqlEngine::new(&store).unwrap();
        let rows = engine.execute("SELECT count(*) FROM emb").unwrap();
        assert_eq!(rows.text_rows()[0][0], "3");
        let sample = engine.execute("SELECT embedding FROM emb LIMIT 1").unwrap();
        assert!(sample.text_rows()[0][0].starts_with('['));

        // A stale row for a vanished block is removed.
        engine
            .execute("INSERT INTO emb VALUES ('deadbeef', '[1]', 'test-model')")
            .unwrap();
        let cleaned = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(cleaned.removed, 1);
    }

    #[test]
    fn sync_refuses_model_change_unless_rebuild() {
        let (endpoint, _) = mock_server();
        let store = store_with(&["# T\n\nbody\n"]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();

        let mut other = c.clone();
        other.model = "other-model".into();
        let err = sync_embeddings(&store, &other, "emb", |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("--rebuild"));

        other.rebuild = true;
        let report = sync_embeddings(&store, &other, "emb", |_, _| {}).unwrap();
        assert_eq!(report.embedded, 2);
    }

    #[test]
    fn sync_rejects_bad_table_name_and_batch_size() {
        let store = store_with(&["# T\n"]);
        let c = EmbedConfig::default();
        assert!(sync_embeddings(&store, &c, "a b", |_, _| {}).is_err());
        let zero = EmbedConfig { batch_size: 0, ..c };
        assert!(sync_embeddings(&store, &zero, "emb", |_, _| {}).is_err());
    }

    #[test]
    fn sync_keeps_the_hnsw_index_current() {
        let (endpoint, _) = mock_server();
        let mut store = store_with(&["# T\n\nbody\n"]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert!(store.find_vector_index("emb", "embedding").is_some());

        // Nothing changed: the index is left alone.
        let idle = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert!(!idle.index_built);

        // New content only appends rows, so the index stays rather than being rebuilt.
        store.add_str("# U\n\nmore text\n").unwrap();
        let more = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert!(more.embedded > 0 && !more.index_built);
        let count = |sql: &str| {
            let out = SqlEngine::new(&store).unwrap().execute(sql).unwrap();
            out.text_rows()[0][0].clone()
        };
        assert_eq!(
            count("SELECT count(*) FROM vector_search('emb', 'embedding', '[1,0,0]', 100)"),
            count("SELECT count(*) FROM emb")
        );

        // Removing a row cannot be done in place, so the index is rebuilt.
        SqlEngine::new(&store)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('stale', '[1,0,0]', 'test-model')")
            .unwrap();
        let removed = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(removed.removed, 1);
        assert!(removed.index_built);
        assert!(store.find_vector_index("emb", "embedding").is_some());
    }

    #[test]
    fn sync_can_skip_the_index() {
        let (endpoint, _) = mock_server();
        let store = store_with(&["# T\n\nbody\n"]);
        let c = EmbedConfig {
            build_index: false,
            ..cfg(endpoint)
        };
        let report = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert!(!report.index_built);
        assert!(store.find_vector_index("emb", "embedding").is_none());
    }

    #[test]
    fn semantic_hits_rank_by_embedding_and_use_the_tables_model() {
        let (endpoint, requests) = mock_server();
        // The mock embeds a text as [length, 0.5, -1], so the closest block to
        // a query is the one whose text has the closest length.
        let store = store_with(&["# a\n\nabcde\n\nabcdefghijklmnopqrstuvwxyz\n"]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        requests.lock().unwrap().clear();

        let asking = EmbedConfig {
            model: "a-different-model".into(),
            ..c
        };
        let hits = semantic_hits(&store, &asking, "emb", "vwxyz", 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].content, "abcde");
        assert!(hits[0].score >= hits[1].score);
        assert_eq!(
            requests.lock().unwrap()[0]["model"],
            "test-model",
            "the query is embedded with the model the table was built with"
        );
    }

    #[test]
    fn sync_rejects_vectors_of_another_dimension_than_the_table_holds() {
        let (endpoint, _) = mock_server();
        let mut store = store_with(&["# T\n\nbody\n"]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        // The mock returns 3-D vectors; pretend the table was built with 2-D.
        SqlEngine::new(&store)
            .unwrap()
            .execute("UPDATE emb SET embedding = '[1, 0]'")
            .unwrap();
        store.add_str("# U\n\nanother block\n").unwrap();

        let err = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("--rebuild"), "{err}");
        let rows = SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT count(*) FROM emb WHERE embedding = '[1, 0]'")
            .unwrap();
        let all = SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT count(*) FROM emb")
            .unwrap();
        assert_eq!(
            rows.text_rows(),
            all.text_rows(),
            "nothing incompatible was stored"
        );

        let mut rebuild = c;
        rebuild.rebuild = true;
        sync_embeddings(&store, &rebuild, "emb", |_, _| {}).unwrap();
    }

    #[test]
    fn hybrid_hits_put_a_keyword_match_first() {
        let (endpoint, _) = mock_server();
        let store = store_with(&["# a\n\nabcde\n\nabcdefghijklmnopqrstuvwxyz\n"]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();

        // By length alone `abcde` is nearest; only the keyword picks the long block.
        let hits = hybrid_hits(&store, &c, "emb", "abcdefghijklmnopqrstuvwxyz", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "abcdefghijklmnopqrstuvwxyz");
        assert!(
            hybrid_hits(&store, &c, "emb", "abcde", 0)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn semantic_hits_fill_the_limit_despite_duplicate_blocks() {
        let (endpoint, _) = mock_server();
        // The mock embeds a text as [length, 0.5, -1]; "aaaaa" appears three
        // times and shares one embedding row.
        let store = store_with(&[
            "# a\n\naaaaa\n",
            "# b\n\naaaaa\n",
            "# c\n\naaaaa\n\nbbbbbbbbbbbb\n",
        ]);
        let c = cfg(endpoint);
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        let hits = semantic_hits(&store, &c, "emb", "aaaaa", 4).unwrap();
        assert_eq!(hits.len(), 4, "{hits:?}");
        assert!(hits.iter().any(|h| h.content == "bbbbbbbbbbbb"));
    }

    #[test]
    fn semantic_hits_explain_what_is_missing() {
        let (endpoint, _) = mock_server();
        let store = store_with(&["# T\n\nbody\n"]);
        let c = cfg(endpoint);

        let no_table = semantic_hits(&store, &c, "emb", "q", 3).unwrap_err();
        assert!(no_table.to_string().contains("mq-db embed"));

        SqlEngine::new(&store)
            .unwrap()
            .execute("CREATE TABLE emb (content_hash TEXT, embedding TEXT, model TEXT)")
            .unwrap();
        let empty = semantic_hits(&store, &c, "emb", "q", 3).unwrap_err();
        assert!(empty.to_string().contains("no embeddings"));

        // Stored vectors of another size than the API returns (3).
        SqlEngine::new(&store)
            .unwrap()
            .execute("INSERT INTO emb VALUES ('h', '[1,2,3,4,5]', 'test-model')")
            .unwrap();
        let mismatch = semantic_hits(&store, &c, "emb", "q", 3).unwrap_err();
        assert!(
            mismatch.to_string().contains("--dimensions 5"),
            "{mismatch}"
        );

        assert!(semantic_hits(&store, &c, "bad name", "q", 3).is_err());
    }

    /// A file-backed store with `docs` documents of `paras` paragraphs each.
    fn file_store(
        docs: usize,
        paras: usize,
    ) -> (tempfile::TempDir, std::path::PathBuf, DocumentStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.mq-db");
        let mut base = DocumentStore::new();
        for d in 0..docs {
            let body: Vec<String> = (0..paras)
                .map(|p| format!("paragraph {d}-{p} text"))
                .collect();
            base.add_str(&format!("# Doc {d}\n\n{}\n", body.join("\n\n")))
                .unwrap();
        }
        base.save(&path).unwrap();
        // Like the CLI: open lazily, then read every block.
        let mut store = DocumentStore::open(&path).unwrap();
        store.load_all_blocks().unwrap();
        store.load_all_indexes().unwrap();
        (dir, path, store)
    }

    #[test]
    fn sync_does_not_grow_the_file_per_batch() {
        let (endpoint, requests) = mock_server();
        let (_dir, path, mut store) = file_store(10, 9);
        let c = cfg(endpoint); // batch size 2 => about 50 API batches
        let report = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(report.embedded, 100);
        assert!(requests.lock().unwrap().len() >= 50);

        let before = std::fs::metadata(&path).unwrap().len();
        store.vacuum(&path).unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        // One INSERT per API batch used to leave dozens of dead copies of the
        // table behind; a handful of writes leaves at most a few.
        assert!(
            before <= after * 3,
            "file is {before} bytes before vacuum, {after} after: embed rewrote the table per batch"
        );
    }

    #[test]
    fn a_failed_run_keeps_the_embeddings_it_already_has() {
        // 3 batches of 2 succeed, then the API starts failing.
        let (endpoint, _) = mock_server_failing_after(3);
        let store = store_with(&["# T\n\na1\n\na2\n\na3\n\na4\n\na5\n\na6\n\na7\n\na8\n"]);
        let c = cfg(endpoint);
        let err = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("failed after"), "{err}");

        let kept = SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT count(*) FROM emb")
            .unwrap();
        assert_eq!(
            kept.text_rows()[0][0],
            "6",
            "the three finished batches were saved"
        );

        // A later run only embeds what is missing.
        let (endpoint, requests) = mock_server();
        let c = cfg(endpoint);
        let resumed = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(resumed.up_to_date, 6);
        assert_eq!(resumed.embedded, 3);
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    /// Answers every request after `delay`, in its own thread, and records the
    /// most requests seen in flight at once.
    fn slow_server(delay: Duration) -> (String, Arc<Mutex<(usize, usize)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let gauge = Arc::new(Mutex::new((0usize, 0usize))); // (now, peak)
        let shared = gauge.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let gauge = shared.clone();
                std::thread::spawn(move || {
                    let body = read_request(&mut stream);
                    {
                        let mut g = gauge.lock().unwrap();
                        g.0 += 1;
                        g.1 = g.1.max(g.0);
                    }
                    std::thread::sleep(delay);
                    gauge.lock().unwrap().0 -= 1;
                    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let data: Vec<serde_json::Value> = req["input"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            serde_json::json!({
                                "index": i,
                                "embedding": [t.as_str().unwrap().len() as f64, 0.5, -1.0]
                            })
                        })
                        .collect();
                    let payload = serde_json::json!({ "data": data }).to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                });
            }
        });
        (format!("http://{addr}/v1"), gauge)
    }

    fn many_docs(n: usize) -> DocumentStore {
        let mut store = DocumentStore::new();
        for i in 0..n {
            store
                .add_str(&format!("# Doc {i}\n\nbody number {i}\n"))
                .unwrap();
        }
        store
    }

    #[test]
    fn requests_run_concurrently_up_to_the_limit() {
        let (endpoint, gauge) = slow_server(Duration::from_millis(150));
        let store = many_docs(6); // 12 blocks, batches of 2 -> 6 requests
        let mut c = cfg(endpoint);
        c.concurrency = 3;
        let report = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(report.embedded, 12);
        let peak = gauge.lock().unwrap().1;
        assert!((2..=3).contains(&peak), "peak in flight was {peak}");

        let (endpoint, gauge) = slow_server(Duration::from_millis(20));
        let mut c = cfg(endpoint);
        c.concurrency = 1;
        sync_embeddings(&store, &c, "emb2", |_, _| {}).unwrap();
        assert_eq!(gauge.lock().unwrap().1, 1);
    }

    #[test]
    fn concurrent_results_land_on_the_right_blocks() {
        let (endpoint, _) = slow_server(Duration::from_millis(5));
        let store = many_docs(10);
        let mut c = cfg(endpoint);
        c.concurrency = 4;
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        // The mock's first component is the text's length, so a mix-up
        // between batches would pair a hash with another block's vector.
        let engine = SqlEngine::new(&store).unwrap();
        let rows = engine
            .execute("SELECT DISTINCT b.content, e.embedding FROM blocks b JOIN emb e ON e.content_hash = b.content_hash")
            .unwrap()
            .text_rows();
        assert!(!rows.is_empty());
        for r in rows {
            let first: f64 = r[1]
                .trim_start_matches('[')
                .split(',')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(first as usize, r[0].len(), "{r:?}");
        }
    }

    #[test]
    fn a_failure_stops_new_requests_and_keeps_finished_batches() {
        let (endpoint, requests) = mock_server_failing_after(2);
        let store = many_docs(10);
        let mut c = cfg(endpoint);
        c.concurrency = 1;
        let err = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        let engine = SqlEngine::new(&store).unwrap();
        let kept = engine.execute("SELECT count(*) FROM emb").unwrap();
        assert_eq!(kept.text_rows()[0][0], "4");
        // Two good requests, then the failing one is tried MAX_ATTEMPTS times.
        assert_eq!(requests.lock().unwrap().len(), 2 + MAX_ATTEMPTS as usize);
    }

    #[test]
    fn batches_stop_at_the_count_and_byte_limits() {
        let texts = ["a"; 5];
        assert_eq!(batch_ranges(&texts, 2), vec![0..2, 2..4, 4..5]);
        assert!(batch_ranges(&[], 2).is_empty());
        let big = "x".repeat(MAX_BATCH_BYTES / 2 + 1);
        let texts = [big.as_str(), big.as_str(), "y"];
        assert_eq!(batch_ranges(&texts, 64), vec![0..1, 1..3]);
        let huge = "x".repeat(MAX_BATCH_BYTES * 2);
        assert_eq!(batch_ranges(&[huge.as_str(), "y"], 64), vec![0..1, 1..2]);
    }

    #[test]
    fn concurrency_must_be_positive() {
        let store = store_with(&["# A\n"]);
        let mut c = cfg("http://127.0.0.1:1/v1".into());
        c.concurrency = 0;
        assert!(sync_embeddings(&store, &c, "emb", |_, _| {}).is_err());
    }

    #[test]
    fn the_cache_spares_a_rebuilt_table() {
        let (endpoint, requests) = mock_server();
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(&["# A\n\none\n", "# B\n\ntwo\n"]);
        let mut c = cfg(endpoint);
        c.cache_dir = Some(dir.path().to_path_buf());
        let first = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!((first.embedded, first.cached), (4, 0));
        let sent = requests.lock().unwrap().len();

        c.rebuild = true;
        let again = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!((again.embedded, again.cached), (4, 4));
        // A different store with some of the same content.
        let other = store_with(&["# A\n\none\n"]);
        let third = sync_embeddings(&other, &c, "emb2", |_, _| {}).unwrap();
        assert_eq!((third.embedded, third.cached), (2, 2));
        assert_eq!(requests.lock().unwrap().len(), sent, "no new requests");

        let engine = SqlEngine::new(&store).unwrap();
        let n = engine.execute("SELECT count(*) FROM emb").unwrap();
        assert_eq!(n.text_rows()[0][0], "4");
    }

    #[test]
    fn the_cache_is_keyed_by_model_and_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let k = |model: &str, dimensions| {
            VectorCache {
                dir: dir.path(),
                endpoint: "http://a",
                model,
                dimensions,
            }
            .path("abc")
        };
        assert_ne!(k("m1", None), k("m2", None));
        assert_ne!(k("m1", None), k("m1", Some(3)));
        assert_ne!(k("m1", Some(3)), k("m1", Some(4)));
        assert_eq!(k("m1", Some(3)), k("m1", Some(3)));
        assert_ne!(k("m1", None), k("m1", None).with_extension("x"));
    }

    #[test]
    fn the_cache_is_keyed_by_endpoint_without_leaking_it() {
        let dir = tempfile::tempdir().unwrap();
        let k = |endpoint: &str| {
            VectorCache {
                dir: dir.path(),
                endpoint,
                model: "m",
                dimensions: None,
            }
            .path("abc")
        };
        assert_ne!(k("http://a/v1"), k("http://b/v1"));
        assert_eq!(k("http://a/v1"), k("http://a/v1/"));
        assert!(
            !k("http://user:secret@a/v1")
                .to_string_lossy()
                .contains("secret")
        );
    }

    #[test]
    fn a_cache_shared_by_two_endpoints_does_not_mix_vectors() {
        let (a, _) = mock_server();
        let (b, requests_b) = mock_server();
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(&["# A\n\none\n"]);
        let mut c = cfg(a);
        c.cache_dir = Some(dir.path().to_path_buf());
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        c.endpoint = b;
        c.rebuild = true;
        let r = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(r.cached, 0);
        assert!(!requests_b.lock().unwrap().is_empty());
    }

    #[test]
    fn conflicting_cached_lengths_defer_to_the_endpoint() {
        let (endpoint, requests) = mock_server();
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(&["# A\n\none\n"]);
        let mut c = cfg(endpoint.clone());
        c.cache_dir = Some(dir.path().to_path_buf());
        let cache = VectorCache {
            dir: dir.path(),
            endpoint: &endpoint,
            model: &c.model,
            dimensions: None,
        };
        let engine = SqlEngine::new(&store).unwrap();
        let hashes = engine
            .execute("SELECT DISTINCT content_hash FROM blocks")
            .unwrap();
        let rows = hashes.text_rows();
        assert!(rows.len() >= 2);
        cache.put(&rows[0][0], &[1.0, 2.0]);
        cache.put(&rows[1][0], &[1.0, 2.0, 3.0]);
        let r = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!(r.cached, 0);
        assert!(!requests.lock().unwrap().is_empty());
        let lens = engine.execute("SELECT count(*) FROM emb").unwrap();
        assert_ne!(lens.text_rows()[0][0], "0");
    }

    #[test]
    fn a_cached_vector_of_the_wrong_size_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = VectorCache {
            dir: dir.path(),
            endpoint: "http://a",
            model: "m",
            dimensions: Some(2),
        };
        cache.put("h", &[1.0, 2.0, 3.0]);
        assert!(cache.get("h").is_none());
        cache.put("h", &[1.0, 2.0]);
        assert_eq!(cache.get("h"), Some(vec![1.0, 2.0]));
    }

    #[test]
    fn damaged_cache_files_are_re_embedded() {
        let (endpoint, requests) = mock_server();
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(&["# A\n\none\n"]);
        let mut c = cfg(endpoint);
        c.cache_dir = Some(dir.path().to_path_buf());
        sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        let mut files = Vec::new();
        for sub in std::fs::read_dir(dir.path()).unwrap() {
            for f in std::fs::read_dir(sub.unwrap().path()).unwrap() {
                files.push(f.unwrap().path());
            }
        }
        assert_eq!(files.len(), 2);
        std::fs::write(&files[0], [1u8, 2, 3]).unwrap(); // not a multiple of 4
        std::fs::write(&files[1], f32::NAN.to_le_bytes()).unwrap();
        c.rebuild = true;
        let before = requests.lock().unwrap().len();
        let report = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!((report.embedded, report.cached), (2, 0));
        assert!(requests.lock().unwrap().len() > before);
    }

    #[test]
    fn an_unwritable_cache_does_not_fail_the_run() {
        let (endpoint, _) = mock_server();
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let store = store_with(&["# A\n\none\n"]);
        let mut c = cfg(endpoint);
        c.cache_dir = Some(blocker.join("cache")); // its parent is a file
        let report = sync_embeddings(&store, &c, "emb", |_, _| {}).unwrap();
        assert_eq!((report.embedded, report.cached), (2, 0));
    }

    #[test]
    fn redirects_are_not_followed() {
        let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = elsewhere.local_addr().unwrap();
        let hit = Arc::new(Mutex::new(false));
        let seen = hit.clone();
        std::thread::spawn(move || {
            if elsewhere.accept().is_ok() {
                *seen.lock().unwrap() = true;
            }
        });
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = origin.local_addr().unwrap();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = origin.accept() {
                read_request(&mut stream);
                let _ = write!(
                    stream,
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/v1/embeddings\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        let mut c = cfg(format!("http://{addr}/v1"));
        c.api_key = Some("sk-secret-key".into());
        let err = embed_batch(&c, &["x".into()]).unwrap_err().to_string();
        assert!(err.contains("307"), "{err}");
        assert!(!err.contains("sk-secret-key"), "{err}");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!*hit.lock().unwrap(), "the redirect was followed");
    }
}
