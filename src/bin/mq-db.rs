//! mq-db CLI – Markdown-specialised embedded database command-line tool.

use std::{
    collections::HashMap,
    io::{BufRead, IsTerminal, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand, ValueEnum};
use mq_db::{
    DatabaseAlias, DocumentStore, MqEngine, QueryOutput, SqlEngine,
    block::BlockType,
    indexes::TokenizerKind,
    sql::{ParsedStatement, Value, html_escape},
};
use serde::Deserialize;

#[cfg(feature = "use_mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// CLI structure

#[derive(Parser)]
#[command(
    name = "mq-db",
    about = "Markdown-specialised embedded database",
    version
)]
struct Cli {
    /// Never offer to migrate a store written in an older file format
    #[arg(long, global = true, conflicts_with = "yes")]
    no_migrate: bool,

    /// Migrate a store written in an older file format without asking (the
    /// original is kept as <db>.v<N>.bak)
    #[arg(long, global = true)]
    yes: bool,

    #[command(subcommand)]
    command: Commands,
}

/// What `maybe_migrate` does: 0 asks on a terminal, 1 never migrates, 2 always does.
static MIGRATE_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// CLI-facing mirror of [`TokenizerKind`] (`clap::ValueEnum` needs a local type).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TokenizerArg {
    Word,
    Bigram,
    Trigram,
}

impl From<TokenizerArg> for TokenizerKind {
    fn from(arg: TokenizerArg) -> Self {
        match arg {
            TokenizerArg::Word => TokenizerKind::Word,
            TokenizerArg::Bigram => TokenizerKind::Bigram,
            TokenizerArg::Trigram => TokenizerKind::Trigram,
        }
    }
}

/// Where to reach the OpenAI-compatible embeddings API, shared by `embed` and
/// `find --semantic`.
#[cfg(feature = "embed")]
#[derive(clap::Args, Debug)]
struct EndpointArgs {
    /// Base URL of the embeddings API (`/embeddings` is appended), e.g.
    /// http://localhost:11434/v1 for Ollama
    #[arg(
        long,
        env = "MQ_DB_EMBED_ENDPOINT",
        default_value = "https://api.openai.com/v1"
    )]
    endpoint: String,

    /// Environment variable holding the API key (not needed for local
    /// servers). The key is never taken from the command line.
    #[arg(long, default_value = "OPENAI_API_KEY")]
    api_key_env: String,

    /// Ask the model for vectors of this size, if it supports that
    #[arg(long)]
    dimensions: Option<usize>,
}

#[cfg(feature = "embed")]
impl EndpointArgs {
    fn config(&self, model: String) -> mq_db::embed::EmbedConfig {
        mq_db::embed::EmbedConfig {
            endpoint: self.endpoint.clone(),
            model,
            // Empty counts as unset: local servers need no key.
            api_key: std::env::var(&self.api_key_env)
                .ok()
                .filter(|k| !k.is_empty()),
            dimensions: self.dimensions,
            ..mq_db::embed::EmbedConfig::default()
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Index Markdown files and save to a .mq-db store file
    Index {
        /// Markdown files or directories to index
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Output store file (default: store.mq-db)
        #[arg(short, long, default_value = "store.mq-db")]
        output: PathBuf,

        /// Recursively walk directories
        #[arg(short, long)]
        recursive: bool,

        /// Do not store source line/column spans (saves ~21 bytes per block)
        #[arg(long)]
        no_spans: bool,

        /// Full-text tokenizer for a new store (default: word). Ignored when
        /// --output already exists; its original choice, from the catalog,
        /// is used instead.
        #[arg(long, value_enum)]
        tokenizer: Option<TokenizerArg>,

        /// Remove catalogued documents whose path is no longer present in
        /// the indexed paths (only applies when --output already exists)
        #[arg(long)]
        prune: bool,
    },

    /// List all indexed documents
    List {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Output format
        #[arg(long, short = 'F', default_value = "table")]
        format: OutputFormat,
    },

    /// Full-text search across all indexed blocks (shortcut for
    /// `sql "SELECT ... WHERE match(content, ...)"`)
    Find {
        /// Search terms (e.g. "error handling")
        query: String,

        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Maximum number of results
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,

        /// Output format
        #[arg(long, short = 'F', default_value = "table")]
        format: OutputFormat,

        /// Rank by meaning instead of keywords. The query is embedded with
        /// the model `mq-db embed` used, so run that first.
        #[cfg(feature = "embed")]
        #[arg(long)]
        semantic: bool,

        /// Table `mq-db embed` stored the embeddings in (with --semantic)
        #[cfg(feature = "embed")]
        #[arg(long, default_value = "embeddings")]
        table: String,

        #[cfg(feature = "embed")]
        #[command(flatten)]
        api: EndpointArgs,
    },

    /// Run an mq query over the store
    Mq {
        /// mq program code (e.g. ".h1", "select(.code_lang == \"rust\")")
        code: String,

        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Output format
        #[arg(long, short = 'F', default_value = "table")]
        format: OutputFormat,
    },

    /// Run a SQL query over the store
    Sql {
        /// SQL query string
        query: Option<String>,

        /// Path to .mq-db store file. Defaults to ./store.mq-db when it
        /// exists; otherwise the query runs on an empty in-memory store,
        /// which can still read files with read_markdown()/read_csv().
        #[arg(short, long)]
        db: Option<PathBuf>,

        /// Query these Markdown files directly instead of a store: a file,
        /// a directory or a glob such as 'docs/**/*.md'. Repeatable.
        #[arg(long, value_name = "PATH|GLOB", conflicts_with = "db")]
        files: Vec<String>,

        /// Read SQL from a file
        #[arg(short, long)]
        file: Option<PathBuf>,

        /// Output format
        #[arg(long, short = 'F', default_value = "table")]
        format: OutputFormat,

        /// Allow UPDATE/DELETE on `blocks` to write changes back to the
        /// source Markdown file (re-parsed in place). Without this flag,
        /// UPDATE/DELETE are rejected.
        #[arg(long)]
        write_back: bool,

        /// Attach another .mq-db store, queryable as <alias>.blocks etc.
        /// Format: PATH:ALIAS. Repeatable.
        #[arg(
            long,
            value_name = "PATH:ALIAS",
            env = "MQ_DB_ATTACH",
            value_delimiter = ','
        )]
        attach: Vec<String>,
    },

    /// Interactive REPL (supports both mq and SQL)
    Repl {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Initial query mode
        #[arg(short, long, default_value = "sql")]
        mode: ReplMode,

        /// Allow UPDATE/DELETE on `blocks` to write changes back to the
        /// source Markdown file (re-parsed in place). Without this flag,
        /// UPDATE/DELETE are rejected.
        #[arg(long)]
        write_back: bool,

        /// Attach another .mq-db store, queryable as <alias>.blocks etc.
        /// Format: PATH:ALIAS. Repeatable.
        #[arg(long, value_name = "PATH:ALIAS")]
        attach: Vec<String>,
    },

    /// Show store statistics
    Stats {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Output format
        #[arg(long, value_enum, default_value_t = StatsFormat::Table)]
        format: StatsFormat,
    },

    /// Verify a store file (format, newest commit, every reachable page, log)
    /// without modifying it; exits with status 1 if anything is wrong
    Check {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Output format
        #[arg(long, value_enum, default_value_t = StatsFormat::Table)]
        format: StatsFormat,
    },

    /// Copy the store to a backup directory as one consistent base backup
    /// (safe while a server has it open) and archive its write-ahead log;
    /// prints the result as JSON
    Backup {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        /// Backup directory (created if missing)
        #[arg(long)]
        to: PathBuf,
    },

    /// List the base backups and archived logs in a backup directory (JSON)
    Backups {
        /// Backup directory
        #[arg(long)]
        from: PathBuf,
    },

    /// Rebuild a store from a backup directory into a new file, as of the
    /// latest archived commit or an earlier point; never touches the backups
    Restore {
        /// Backup directory
        #[arg(long)]
        from: PathBuf,

        /// New store file to create (must not exist)
        #[arg(short, long)]
        output: PathBuf,

        /// Restore to the last commit at or before this time (RFC 3339,
        /// e.g. 2026-12-06T09:05:03Z)
        #[arg(long, conflicts_with = "to_generation")]
        to_time: Option<String>,

        /// Restore to this commit generation (generations restart after a
        /// vacuum; prefer --to-time when the directory holds several logs)
        #[arg(long)]
        to_generation: Option<u64>,
    },

    /// Manage the write-ahead log (<db>.wal)
    Wal {
        #[command(subcommand)]
        command: WalCommands,
    },

    /// Compact the store file, reclaiming dead space left by write-back
    /// edits, DROP TABLE/VIEW, and re-indexing changed files
    Vacuum {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
    },

    /// Compute embeddings for blocks that have none yet, using an
    /// OpenAI-compatible `/embeddings` endpoint, and store them in a table
    /// for `cosine_similarity()` search. Re-running only embeds new or
    /// changed blocks.
    #[cfg(feature = "embed")]
    Embed {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,

        #[command(flatten)]
        api: EndpointArgs,

        /// Embedding model name
        #[arg(
            long,
            env = "MQ_DB_EMBED_MODEL",
            default_value = "text-embedding-3-small"
        )]
        model: String,

        /// Table that holds the embeddings (content_hash, embedding, model)
        #[arg(long, default_value = "embeddings")]
        table: String,

        /// Texts per request
        #[arg(long, default_value_t = 64)]
        batch_size: usize,

        /// Replace all stored embeddings, e.g. after changing model
        #[arg(long)]
        rebuild: bool,

        /// Do not build or refresh the hnsw index on the table
        #[arg(long)]
        no_index: bool,
    },

    /// Show all blocks in a document
    Show {
        /// Document ID to show
        doc_id: u32,

        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
    },

    /// Launch the interactive TUI
    Tui {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
    },

    /// Start an HTTP server that accepts SQL and mq queries
    Serve {
        /// Path to .mq-db store file
        #[arg(short, long, default_value = "store.mq-db", env = "MQ_DB_DB")]
        db: PathBuf,

        /// Host to listen on
        #[arg(long, default_value = "127.0.0.1", env = "MQ_DB_HOST")]
        host: String,

        /// Port to listen on (0 picks a free port; the chosen address is printed
        /// as a JSON line on stdout)
        #[arg(short, long, default_value_t = 7878, env = "MQ_DB_PORT")]
        port: u16,

        /// Request timeout in seconds
        #[arg(long, env = "MQ_DB_TIMEOUT")]
        timeout: Option<u64>,

        /// Rate limit: max requests per second per IP
        #[arg(long, env = "MQ_DB_RATE_LIMIT")]
        rate_limit: Option<u32>,

        /// Allow statements that change data (CREATE/DROP TABLE, INSERT, UPDATE,
        /// DELETE on your own tables) and keep them across restarts. Without
        /// this flag the server is read-only. Holds the store's write lock.
        #[arg(long, env = "MQ_DB_WRITABLE")]
        writable: bool,

        /// Log one JSON line per request to stderr (with the caller's
        /// `traceparent` trace id). The SQL text is never logged.
        #[arg(long, value_enum, default_value_t = LogFormat::Off, env = "MQ_DB_LOG_FORMAT")]
        log_format: LogFormat,

        /// Also log (as a warning, in JSON) every /sql and /mq request that
        /// takes at least this many milliseconds, whatever --log-format is
        #[arg(long, env = "MQ_DB_SLOW_QUERY_MS")]
        slow_query_ms: Option<u64>,

        /// On SIGTERM/SIGINT stop accepting connections and wait up to this many
        /// seconds for running requests; exit with status 1 if they do not finish
        #[arg(long, default_value_t = 30, env = "MQ_DB_SHUTDOWN_TIMEOUT")]
        shutdown_timeout: u64,

        /// Required API key (via Api-Key header or Authorization: Bearer <key>)
        #[arg(long, env = "MQ_DB_API_KEY")]
        api_key: Option<String>,

        /// Required Basic auth credentials in user:password format
        #[arg(long, env = "MQ_DB_BASIC_AUTH")]
        basic_auth: Option<String>,

        /// Path to TLS certificate file (PEM); requires --tls-key
        #[arg(long, requires = "tls_key", env = "MQ_DB_TLS_CERT")]
        tls_cert: Option<PathBuf>,

        /// Path to TLS private key file (PEM); requires --tls-cert
        #[arg(long, requires = "tls_cert", env = "MQ_DB_TLS_KEY")]
        tls_key: Option<PathBuf>,

        /// Attach another .mq-db store, queryable as <alias>.blocks etc.
        /// Format: PATH:ALIAS. Repeatable.
        #[arg(long, value_name = "PATH:ALIAS")]
        attach: Vec<String>,
    },
}

#[derive(Subcommand)]
enum WalCommands {
    /// Start logging every commit to <db>.wal (allows crash redo and
    /// point-in-time restore). Take a base backup afterwards.
    Enable {
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
    },
    /// Show the log's timeline and whether it matches the store (JSON)
    Status {
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
    },
    /// Copy the log's new commits into a backup directory (JSON)
    Archive {
        #[arg(short, long, default_value = "store.mq-db")]
        db: PathBuf,
        /// Backup directory
        #[arg(long)]
        to: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum LogFormat {
    /// No per-request log (default)
    Off,
    /// One JSON object per line on stderr
    Json,
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum StatsFormat {
    /// Human-readable summary (default)
    Table,
    /// One JSON object, for scripts and monitoring
    Json,
}

#[derive(Clone, ValueEnum, Debug, Default)]
enum OutputFormat {
    /// Unicode box-drawing table (default)
    #[default]
    Table,
    /// JSON array of objects
    Json,
    /// CSV with header row
    Csv,
    /// Tab-separated values with header row
    Tsv,
    /// GFM Markdown table / reconstructed Markdown (for mq)
    Markdown,
    /// HTML table / HTML blocks (for mq)
    Html,
}

#[derive(Clone, ValueEnum, Debug)]
enum ReplMode {
    Mq,
    Sql,
}

impl std::fmt::Display for ReplMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplMode::Mq => write!(f, "mq"),
            ReplMode::Sql => write!(f, "sql"),
        }
    }
}

// Helpers

/// If `db` was written by an older but still-readable `mq-db` file format,
/// offers to migrate it in place before any command opens it.
///
/// Only prompts on an interactive terminal; non-interactive runs (scripts,
/// `serve`) are left alone so they never block waiting on stdin; the current
/// store file formats stay readable without migrating (see
/// `DocumentStore::open`'s doc comment for the one mode that still requires
/// it: in-place writes to an existing store).
fn maybe_migrate(db: &Path) -> anyhow::Result<()> {
    let version = match DocumentStore::file_version(db) {
        Ok(v) => v,
        Err(_) => return Ok(()), // let the real loader below surface the error
    };
    let policy = MIGRATE_POLICY.load(std::sync::atomic::Ordering::SeqCst);
    if version == mq_db::storage::page::FILE_VERSION
        || policy == 1
        || (policy == 0 && !std::io::stdin().is_terminal())
    {
        return Ok(());
    }

    if policy == 0 {
        eprint!(
            "'{}' uses mq-db file format v{version}; the current format is v{}.\n\
             Migrate it now? Secondary indexes will be rebuilt and the original \
             file backed up. [y/N] ",
            db.display(),
            mq_db::storage::page::FILE_VERSION
        );
        std::io::stderr().flush().ok();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(());
        }
    }

    let backup = PathBuf::from(format!("{}.v{version}.bak", db.display()));
    if backup.exists() {
        anyhow::bail!(
            "Refusing to migrate: backup path already exists: {}",
            backup.display()
        );
    }
    std::fs::copy(db, &backup)?;

    match DocumentStore::migrate(db) {
        Ok(_) => {
            eprintln!(
                "Migrated '{}' to v{}. Backup kept at '{}'.",
                db.display(),
                mq_db::storage::page::FILE_VERSION,
                backup.display()
            );
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&backup);
            anyhow::bail!("Migration failed: {e}");
        }
    }
}

fn load_store(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }
    maybe_migrate(db)?;
    DocumentStore::load(db).map_err(|e| anyhow::anyhow!("Failed to load store: {}", e))
}

const DEFAULT_DB: &str = "store.mq-db";

fn store_from_files(patterns: &[String]) -> anyhow::Result<DocumentStore> {
    let mut files = Vec::new();
    for pattern in patterns {
        files.extend(mq_db::discover::expand_markdown_glob(pattern)?);
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        anyhow::bail!("--files matched no Markdown files");
    }
    let mut store = DocumentStore::new();
    store.set_tokenizer(mq_db::indexes::detect_tokenizer(&files))?;
    let report = store.reindex_paths(&files, false)?;
    for (path, err) in &report.failed {
        eprintln!("Warning: {}: {}", path.display(), err);
    }
    store.load_all_indexes()?;
    Ok(store)
}

// Long-lived stores would otherwise rebuild every index in each `SqlEngine::new`.
fn load_store_for_queries(db: &Path) -> anyhow::Result<DocumentStore> {
    let mut store = load_store(db)?;
    store
        .load_all_indexes()
        .map_err(|e| anyhow::anyhow!("Failed to build indexes: {}", e))?;
    Ok(store)
}

/// Open the store in lazy mode and load blocks + indexes ready for SQL execution.
fn open_store_for_sql(db: &Path) -> anyhow::Result<DocumentStore> {
    open_store(db, true)
}

/// Like [`open_store_for_sql`], but skips loading blocks and indexes when
/// `with_blocks` is false (the query reads catalog metadata only).
fn open_store(db: &Path, with_blocks: bool) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }
    maybe_migrate(db)?;
    let mut store =
        DocumentStore::open(db).map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))?;
    if !with_blocks {
        return Ok(store);
    }
    store
        .load_all_blocks()
        .map_err(|e| anyhow::anyhow!("Failed to load blocks: {}", e))?;
    store
        .load_all_indexes()
        .map_err(|e| anyhow::anyhow!("Failed to load indexes: {}", e))?;
    Ok(store)
}

/// Parses `--attach PATH:ALIAS` values and attaches each to `store`. Splits
/// on the *last* `:` so a Windows drive-letter path still works.
fn attach_all(store: &DocumentStore, specs: &[String]) -> anyhow::Result<()> {
    for spec in specs {
        let (path, alias) = spec.rsplit_once(':').ok_or_else(|| {
            anyhow::anyhow!("--attach expects PATH:ALIAS, e.g. other.mq-db:other")
        })?;
        let alias = DatabaseAlias::parse(alias)
            .map_err(|e| anyhow::anyhow!("Failed to attach '{}': {}", path, e))?;
        store
            .attach(alias, Path::new(path))
            .map_err(|e| anyhow::anyhow!("Failed to attach '{}': {}", path, e))?;
    }
    Ok(())
}

/// Load only catalog metadata (zone maps, paths, block counts), no block data.
/// Use this for commands that don't need block content.
fn load_catalog_store(db: &Path) -> anyhow::Result<DocumentStore> {
    if !db.exists() {
        anyhow::bail!(
            "Store file not found: {}\nRun `mq-db index <files...>` to create it.",
            db.display()
        );
    }
    maybe_migrate(db)?;
    DocumentStore::load_catalog_only(db).map_err(|e| anyhow::anyhow!("Failed to load store: {}", e))
}

fn bar(count: usize, max: usize, width: usize) -> String {
    if max == 0 {
        return " ".repeat(width);
    }
    let filled = (count * width / max).min(width);
    let empty = width - filled;
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Wraps each `(start, end)` char range in bold-yellow ANSI codes.
/// `ranges` must be sorted and non-overlapping.
fn highlight_ansi(text: &str, ranges: &[(usize, usize)]) -> String {
    if ranges.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + ranges.len() * 9);
    let mut i = 0;
    for &(s, e) in ranges {
        let s = s.min(chars.len());
        let e = e.min(chars.len());
        if s > i {
            out.extend(&chars[i..s]);
        }
        if e > s {
            out.push_str("\x1b[1;33m");
            out.extend(&chars[s..e]);
            out.push_str("\x1b[0m");
        }
        i = i.max(e);
    }
    if i < chars.len() {
        out.extend(&chars[i..]);
    }
    out
}

/// Like [`block_type_icon`] but keyed by string, since `find` results come
/// back as SQL row strings rather than typed blocks.
fn block_type_icon_str(block_type: &str) -> &'static str {
    match block_type {
        "heading" => "#",
        "paragraph" => "¶",
        "code" => "{}",
        "list" => "•",
        "table_cell" | "table_row" | "table_align" => "▦",
        "blockquote" => "❝",
        "horizontal_rule" => "─",
        "html" => "<>",
        "yaml" | "toml" => "≡",
        "math" => "∑",
        "definition" => "§",
        "footnote" => "†",
        _ => "?",
    }
}

fn block_type_icon(bt: &BlockType) -> &'static str {
    match bt {
        BlockType::Heading => "#",
        BlockType::Paragraph => "¶",
        BlockType::Code => "{}",
        BlockType::List => "•",
        BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign => "▦",
        BlockType::Blockquote => "❝",
        BlockType::HorizontalRule => "─",
        BlockType::Html => "<>",
        BlockType::Yaml | BlockType::Toml => "≡",
        BlockType::Math => "∑",
        BlockType::Definition => "§",
        BlockType::Footnote => "†",
    }
}

// Main

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    MIGRATE_POLICY.store(
        if cli.yes {
            2
        } else if cli.no_migrate {
            1
        } else {
            0
        },
        std::sync::atomic::Ordering::SeqCst,
    );

    match cli.command {
        // index
        Commands::Index {
            paths,
            output,
            recursive,
            no_spans,
            tokenizer,
            prune,
        } => {
            let files = mq_db::discover::collect_markdown_files(&paths, recursive);
            if files.is_empty() {
                if let Some(missing) = paths.iter().find(|p| !p.exists()) {
                    anyhow::bail!("Path not found: {}", missing.display());
                }
                eprintln!("note: no Markdown files found in the specified paths");
            }

            let is_new_store = !output.exists();
            let mut store = if is_new_store {
                let mut store = DocumentStore::new();
                if no_spans {
                    store.set_store_spans(false);
                }
                let kind = match tokenizer {
                    Some(t) => t.into(),
                    None => {
                        let detected = mq_db::indexes::detect_tokenizer(&files);
                        if detected != TokenizerKind::Word {
                            eprintln!(
                                "note: CJK text detected, using the {detected:?} tokenizer (override with --tokenizer)"
                            );
                        }
                        detected
                    }
                };
                store.set_tokenizer(kind).map_err(|e| anyhow::anyhow!(e))?;
                store
            } else {
                maybe_migrate(&output)?;
                let store = DocumentStore::open(&output)
                    .map_err(|e| anyhow::anyhow!("Failed to open store: {}", e))?;
                if let Some(arg) = tokenizer {
                    let requested: TokenizerKind = arg.into();
                    if requested != store.tokenizer() {
                        eprintln!(
                            "warning: --tokenizer {arg:?} ignored; {} already uses {:?}",
                            output.display(),
                            store.tokenizer()
                        );
                    }
                }
                store
            };

            let report = store
                .reindex_paths(&files, prune)
                .map_err(|e| anyhow::anyhow!("Failed to reindex: {}", e))?;

            if is_new_store {
                store
                    .save(&output)
                    .map_err(|e| anyhow::anyhow!("Failed to save store: {}", e))?;
            }

            for path in &report.added {
                eprintln!("  + {}", path.display());
            }
            for path in &report.updated {
                eprintln!("  ~ {}", path.display());
            }
            for path in &report.removed {
                eprintln!("  - {}", path.display());
            }
            for (path, err) in &report.failed {
                eprintln!("  ✗ {}: {}", path.display(), err);
            }

            println!(
                "\n{} added, {} updated, {} unchanged, {} removed{} → {}",
                report.added.len(),
                report.updated.len(),
                report.unchanged,
                report.removed.len(),
                if report.failed.is_empty() {
                    String::new()
                } else {
                    format!(", {} failed", report.failed.len())
                },
                output.display()
            );
        }

        // list
        Commands::List { db, format } => {
            // Catalog-only: skip deserialising all block data for a listing.
            let store = load_catalog_store(&db)?;
            if store.is_empty() {
                println!("(no documents indexed)");
                return Ok(());
            }

            match format {
                OutputFormat::Json
                | OutputFormat::Csv
                | OutputFormat::Tsv
                | OutputFormat::Markdown
                | OutputFormat::Html => {
                    let engine = SqlEngine::new(&store).map_err(|e| anyhow::anyhow!("{}", e))?;
                    let out = engine
                        .execute("SELECT id, path, title, tags FROM documents")
                        .map_err(|e| anyhow::anyhow!("{}", e))?;
                    match format {
                        OutputFormat::Json => print!("{}", out.to_json()),
                        OutputFormat::Csv => print!("{}", out.to_csv()),
                        OutputFormat::Tsv => print!("{}", out.to_tsv()),
                        OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
                        OutputFormat::Html => print!("{}", out.to_html_table()),
                        OutputFormat::Table => unreachable!(),
                    }
                }
                OutputFormat::Table => {
                    // Compute column widths
                    let path_width = store
                        .documents()
                        .iter()
                        .map(|d| {
                            d.path
                                .as_ref()
                                .map(|p| p.to_string_lossy().len())
                                .unwrap_or(10)
                                .min(52)
                        })
                        .max()
                        .unwrap_or(10)
                        .max(12); // "Path / Title" header
                    let tag_width = store
                        .documents()
                        .iter()
                        .map(|d| d.zone_maps.tags.join(", ").len())
                        .max()
                        .unwrap_or(0)
                        .max(4); // "Tags" header

                    let sep_id = "──────";
                    let sep_path = "─".repeat(path_width + 2);
                    let sep_blocks = "────────";
                    let sep_tags = "─".repeat(tag_width.max(4) + 2);

                    println!("┌{}┬{}┬{}┬{}┐", sep_id, sep_path, sep_blocks, sep_tags);
                    println!(
                        "│ {:<4} │ {:<path_width$} │ {:>6} │ {:<tag_w$} │",
                        "ID",
                        "Path / Title",
                        "Blocks",
                        "Tags",
                        path_width = path_width,
                        tag_w = tag_width.max(4),
                    );
                    println!("├{}┼{}┼{}┼{}┤", sep_id, sep_path, sep_blocks, sep_tags);

                    for doc in store.documents() {
                        let path_str = doc
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| {
                                doc.zone_maps
                                    .title
                                    .clone()
                                    .unwrap_or_else(|| format!("<doc {}>", doc.id))
                            });
                        let path_display = if path_str.len() > path_width {
                            format!("…{}", &path_str[path_str.len() - path_width + 1..])
                        } else {
                            path_str.clone()
                        };
                        let tags = doc.zone_maps.tags.join(", ");
                        println!(
                            "│ {:>4} │ {:<path_width$} │ {:>6} │ {:<tag_w$} │",
                            doc.id,
                            path_display,
                            doc.block_count,
                            tags,
                            path_width = path_width,
                            tag_w = tag_width.max(4),
                        );
                    }

                    println!("└{}┴{}┴{}┴{}┘", sep_id, sep_path, sep_blocks, sep_tags);
                    println!(
                        "{} document{}",
                        store.len(),
                        if store.len() == 1 { "" } else { "s" }
                    );
                }
            }
        }

        // find
        Commands::Find {
            query,
            db,
            limit,
            format,
            #[cfg(feature = "embed")]
            semantic,
            #[cfg(feature = "embed")]
            table,
            #[cfg(feature = "embed")]
            api,
        } => {
            let store = open_store_for_sql(&db)?;
            #[cfg(feature = "embed")]
            let hits = if semantic {
                // The model is read from the table; this one is only a fallback.
                mq_db::embed::semantic_hits(
                    &store,
                    &api.config(String::new()),
                    &table,
                    &query,
                    limit,
                )
            } else {
                mq_db::search::find_hits(&store, &query, limit)
            };
            #[cfg(not(feature = "embed"))]
            let hits = mq_db::search::find_hits(&store, &query, limit);
            let hits = hits.map_err(|e| anyhow::anyhow!("{}", e))?;

            if hits.is_empty() {
                println!("(no matches for \"{}\")", query);
                return Ok(());
            }

            match format {
                OutputFormat::Table => {
                    let color =
                        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                    for hit in &hits {
                        let (snippet, ranges) = mq_db::search::snippet(&hit.content, &query, 100);
                        let snippet = if color {
                            highlight_ansi(&snippet, &ranges)
                        } else {
                            snippet
                        };
                        println!(
                            "{}  {}  {:>5.2}  {}",
                            hit.path,
                            block_type_icon_str(&hit.block_type),
                            hit.score,
                            snippet
                        );
                    }
                    println!(
                        "\n{} match{}",
                        hits.len(),
                        if hits.len() == 1 { "" } else { "es" }
                    );
                }
                _ => {
                    let out = QueryOutput {
                        columns: vec![
                            "path".to_string(),
                            "type".to_string(),
                            "content".to_string(),
                            "score".to_string(),
                        ],
                        rows: hits
                            .iter()
                            .map(|h| {
                                vec![
                                    Value::str(h.path.as_str()),
                                    Value::str(h.block_type.as_str()),
                                    Value::str(h.content.as_str()),
                                    Value::Float(h.score),
                                ]
                            })
                            .collect(),
                    };
                    match format {
                        OutputFormat::Json => print!("{}", out.to_json()),
                        OutputFormat::Csv => print!("{}", out.to_csv()),
                        OutputFormat::Tsv => print!("{}", out.to_tsv()),
                        OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
                        OutputFormat::Html => print!("{}", out.to_html_table()),
                        OutputFormat::Table => unreachable!(),
                    }
                }
            }
        }

        // mq
        Commands::Mq { code, db, format } => {
            let store = load_store(&db)?;
            let results =
                MqEngine::eval_store(&code, &store).map_err(|e| anyhow::anyhow!("{}", e))?;
            if results.is_empty() {
                println!("(no results)");
            } else {
                match format {
                    OutputFormat::Json => {
                        let items: Vec<String> = results
                            .iter()
                            .map(|s| {
                                format!(
                                    "\"{}\"",
                                    s.replace('\\', "\\\\")
                                        .replace('"', "\\\"")
                                        .replace('\n', "\\n")
                                )
                            })
                            .collect();
                        println!("[{}]", items.join(","));
                    }
                    OutputFormat::Csv => {
                        println!("content");
                        for line in &results {
                            let cell = if line.contains(',')
                                || line.contains('"')
                                || line.contains('\n')
                            {
                                format!("\"{}\"", line.replace('"', "\"\""))
                            } else {
                                line.clone()
                            };
                            println!("{}", cell);
                        }
                    }
                    OutputFormat::Tsv => {
                        println!("content");
                        for line in &results {
                            println!("{}", line);
                        }
                    }
                    OutputFormat::Markdown => {
                        println!("{}", mq_to_markdown(&results));
                    }
                    OutputFormat::Html => {
                        print!("{}", mq_to_html(&results));
                    }
                    OutputFormat::Table => {
                        for line in &results {
                            println!("{}", line);
                        }
                    }
                }
            }
        }

        // sql
        Commands::Sql {
            query,
            db,
            files,
            file,
            format,
            write_back,
            attach,
        } => {
            let sql = if let Some(f) = file {
                std::fs::read_to_string(&f)
                    .map_err(|e| anyhow::anyhow!("Cannot read file {}: {}", f.display(), e))?
            } else if let Some(q) = query {
                q
            } else {
                anyhow::bail!("Provide a query argument or --file <path>");
            };

            let parsed = ParsedStatement::parse(&sql).map_err(|e| anyhow::anyhow!("{}", e))?;
            if !write_back && parsed.needs_write_back() {
                anyhow::bail!(
                    "UPDATE/DELETE would write back to the source Markdown file; pass --write-back to allow this."
                );
            }

            let needs_blocks = write_back || !attach.is_empty() || parsed.needs_blocks();
            let mut store = if !files.is_empty() {
                store_from_files(&files)?
            } else {
                match db {
                    Some(db) => open_store(&db, needs_blocks)?,
                    None if Path::new(DEFAULT_DB).exists() => {
                        open_store(Path::new(DEFAULT_DB), needs_blocks)?
                    }
                    None => DocumentStore::new(),
                }
            };
            attach_all(&store, &attach)?;
            let out = if write_back {
                store.execute_parsed_mut(&parsed)
            } else {
                SqlEngine::new(&store).and_then(|e| e.execute_parsed(&parsed))
            }
            .map_err(|e| anyhow::anyhow!("{}", e))?;
            match format {
                OutputFormat::Table => print!("{}", out.to_table()),
                OutputFormat::Json => print!("{}", out.to_json()),
                OutputFormat::Csv => print!("{}", out.to_csv()),
                OutputFormat::Tsv => print!("{}", out.to_tsv()),
                OutputFormat::Markdown => print!("{}", out.to_markdown_table()),
                OutputFormat::Html => print!("{}", out.to_html_table()),
            }
        }

        // repl
        Commands::Repl {
            db,
            mode,
            write_back,
            attach,
        } => {
            let store = open_store_for_sql(&db)?;
            attach_all(&store, &attach)?;
            run_repl(store, mode, write_back)?;
        }

        // stats
        Commands::Stats { db, format } => {
            let store = load_store(&db)?;
            let stats = store.stats();

            if matches!(format, StatsFormat::Json) {
                let counts = |v: Vec<(String, usize)>, key: &str| {
                    v.into_iter()
                        .map(|(k, n)| serde_json::json!({ key: k, "count": n }))
                        .collect::<Vec<_>>()
                };
                println!(
                    "{}",
                    serde_json::json!({
                        "documents": stats.documents,
                        "blocks": stats.blocks,
                        "store_bytes": std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0),
                        "store_format": mq_db::storage::page::FILE_VERSION,
                        "block_types": counts(
                            stats.block_type_counts.iter().map(|(t, n)| (t.as_str().to_string(), *n)).collect(),
                            "type"
                        ),
                        "code_languages": counts(stats.code_lang_counts.clone(), "language"),
                    })
                );
                return Ok(());
            }

            println!("  Documents  {}", stats.documents);
            println!("  Blocks     {}", stats.blocks);

            let max_type = stats
                .block_type_counts
                .first()
                .map(|(_, v)| *v)
                .unwrap_or(1);

            println!("\n  Block types");
            println!("  {}", "─".repeat(56));
            for (bt, count) in &stats.block_type_counts {
                let pct = count * 100 / stats.blocks.max(1);
                let b = bar(*count, max_type, 20);
                let icon = block_type_icon(bt);
                println!(
                    "  {:>2}  {:<12}  {}  {:>5}  ({:>2}%)",
                    icon,
                    bt.as_str(),
                    b,
                    count,
                    pct,
                );
            }

            if !stats.code_lang_counts.is_empty() {
                let max_lang = stats.code_lang_counts.first().map(|(_, v)| *v).unwrap_or(1);
                let total_code: usize = stats.code_lang_counts.iter().map(|(_, v)| v).sum();

                println!("\n  Code languages");
                println!("  {}", "─".repeat(56));
                for (lang, count) in &stats.code_lang_counts {
                    let pct = count * 100 / total_code.max(1);
                    let b = bar(*count, max_lang, 20);
                    println!("  {{}}  {:<12}  {}  {:>5}  ({:>2}%)", lang, b, count, pct);
                }
            }
        }

        // check
        Commands::Check { db, format } => {
            let report = mq_db::backup::check(&db);
            match format {
                StatsFormat::Json => println!("{}", serde_json::to_string(&report)?),
                StatsFormat::Table => {
                    println!("  Store         {}", report.path);
                    let show = |v: Option<String>| v.unwrap_or_else(|| "-".into());
                    println!(
                        "  Format        {}",
                        show(report.store_format.map(|v| format!("v{v}")))
                    );
                    println!(
                        "  Generation    {}",
                        show(report.generation.map(|v| v.to_string()))
                    );
                    println!(
                        "  Documents     {}",
                        show(report.documents.map(|v| v.to_string()))
                    );
                    println!(
                        "  Blocks        {}",
                        show(report.blocks.map(|v| v.to_string()))
                    );
                    println!(
                        "  Pages         {} committed, {} in file",
                        show(report.committed_pages.map(|v| v.to_string())),
                        show(report.physical_pages.map(|v| v.to_string()))
                    );
                    if let Some(w) = &report.wal {
                        println!("  Log           timeline {} ({})", w.timeline, w.state);
                    }
                    if report.ok {
                        println!("\n  OK");
                    } else {
                        println!();
                        for p in &report.problems {
                            println!("  PROBLEM  {p}");
                        }
                    }
                }
            }
            if !report.ok {
                std::process::exit(1);
            }
        }

        // backup
        Commands::Backup { db, to } => {
            if !db.exists() {
                anyhow::bail!("Store file not found: {}", db.display());
            }
            maybe_migrate(&db)?;
            let info = mq_db::backup::take_backup(&db, &to)?;
            let logs = if mq_db::wal::path_for(&db).exists() {
                mq_db::backup::archive_wal(&db, &to)?
            } else {
                Vec::new()
            };
            println!(
                "{}",
                serde_json::json!({ "backup": info, "archived_logs": logs })
            );
        }

        // backups
        Commands::Backups { from } => {
            println!(
                "{}",
                serde_json::to_string(&mq_db::backup::list_backups(&from)?)?
            );
        }

        // restore
        Commands::Restore {
            from,
            output,
            to_time,
            to_generation,
        } => {
            use mq_db::backup::Target;
            let target = match (to_time, to_generation) {
                (Some(t), _) => {
                    Target::Time(mq_db::backup::parse_timestamp(&t).ok_or_else(|| {
                        anyhow::anyhow!(
                            "Cannot read time {t:?}; use RFC 3339, e.g. 2026-12-06T09:05:03Z"
                        )
                    })?)
                }
                (None, Some(g)) => Target::Generation(g),
                (None, None) => Target::Latest,
            };
            let report = mq_db::backup::restore(&from, target, &output)?;
            println!("{}", serde_json::to_string(&report)?);
        }

        // wal
        Commands::Wal { command } => match command {
            WalCommands::Enable { db } => {
                let store = open_store(&db, false)?;
                let h = store.enable_wal()?;
                println!(
                    "{}",
                    serde_json::json!({
                        "timeline": format!("{:016x}", h.timeline),
                        "base_generation": h.base_generation,
                        "log": mq_db::wal::path_for(&db),
                        "next": "take a base backup with `mq-db backup` so the log has something to continue",
                    })
                );
            }
            WalCommands::Status { db } => {
                let report = mq_db::backup::check(&db);
                println!(
                    "{}",
                    serde_json::json!({
                        "enabled": report.wal.is_some(),
                        "generation": report.generation,
                        "wal": report.wal,
                    })
                );
            }
            WalCommands::Archive { db, to } => {
                println!(
                    "{}",
                    serde_json::to_string(&mq_db::backup::archive_wal(&db, &to)?)?
                );
            }
        },

        // vacuum
        Commands::Vacuum { db } => {
            let mut store = open_store_for_sql(&db)?;
            let report = store
                .vacuum(&db)
                .map_err(|e| anyhow::anyhow!("Failed to vacuum store: {}", e))?;
            let reclaimed = report.bytes_reclaimed();
            println!("  Pages before   {}", report.pages_before);
            println!("  Pages after    {}", report.pages_after);
            println!("  Reclaimed      {}", format_bytes(reclaimed));
        }

        // embed
        #[cfg(feature = "embed")]
        Commands::Embed {
            db,
            api,
            model,
            table,
            batch_size,
            rebuild,
            no_index,
        } => {
            let store = open_store_for_sql(&db)?;
            let cfg = mq_db::embed::EmbedConfig {
                batch_size,
                rebuild,
                build_index: !no_index,
                ..api.config(model)
            };
            let report = mq_db::embed::sync_embeddings(&store, &cfg, &table, |done, total| {
                eprint!("\r  embedded {done}/{total}");
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if report.embedded > 0 {
                eprintln!();
            }
            println!(
                "{} embedded, {} up to date, {} removed → table '{}'{}",
                report.embedded,
                report.up_to_date,
                report.removed,
                table,
                if report.index_built {
                    ", index rebuilt"
                } else {
                    ""
                }
            );
        }

        // show
        Commands::Show { doc_id, db } => {
            let store = load_store(&db)?;
            let doc = store
                .get_document(doc_id)
                .ok_or_else(|| anyhow::anyhow!("Document {} not found", doc_id))?;

            let path = doc
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("<doc {}>", doc.id));

            println!("  {}", path);
            if let Some(title) = &doc.zone_maps.title {
                println!("  title   {}", title);
            }
            println!("  blocks  {}", doc.blocks.len());
            if !doc.zone_maps.tags.is_empty() {
                println!("  tags    {}", doc.zone_maps.tags.join(", "));
            }
            println!();

            // Column widths
            let pre_w = doc
                .blocks
                .iter()
                .map(|b| digits(b.pre))
                .max()
                .unwrap_or(3)
                .max(3);
            let post_w = doc
                .blocks
                .iter()
                .map(|b| digits(b.post))
                .max()
                .unwrap_or(4)
                .max(4);

            println!(
                "  {:<pre_w$}  {:<post_w$}  {:<16}  content",
                "pre",
                "post",
                "type",
                pre_w = pre_w,
                post_w = post_w,
            );
            println!(
                "  {}  {}  {}  {}",
                "─".repeat(pre_w),
                "─".repeat(post_w),
                "─".repeat(16),
                "─".repeat(40),
            );

            for block in &doc.blocks {
                let depth = block.heading_depth().unwrap_or(0) as usize;
                let indent = if depth > 1 {
                    "  ".repeat(depth - 1).to_string()
                } else {
                    String::new()
                };
                let type_label = match block.block_type {
                    BlockType::Heading => {
                        format!("heading H{}", block.heading_depth().unwrap_or(0))
                    }
                    ref bt => bt.as_str().to_string(),
                };
                let preview: String = block.content.chars().take(48).collect();
                let preview = if block.content.chars().count() > 48 {
                    format!("{}…", preview)
                } else {
                    preview
                };
                // Strip newlines for display
                let preview = preview.replace('\n', " ");
                println!(
                    "  {:<pre_w$}  {:<post_w$}  {:<16}  {}{}",
                    block.pre,
                    block.post,
                    type_label,
                    indent,
                    preview,
                    pre_w = pre_w,
                    post_w = post_w,
                );
            }
        }

        // tui
        Commands::Tui { db } => {
            let store = if db.exists() {
                load_store_for_queries(&db)?
            } else {
                eprintln!(
                    "No store found at {}. Starting with empty store.",
                    db.display()
                );
                DocumentStore::new()
            };
            mq_db::tui::run(store).map_err(|e| anyhow::anyhow!("{}", e))?;
        }

        // serve
        Commands::Serve {
            db,
            host,
            port,
            timeout,
            rate_limit,
            shutdown_timeout,
            writable,
            log_format,
            slow_query_ms,
            api_key,
            basic_auth,
            tls_cert,
            tls_key,
            attach,
        } => {
            // A writable server keeps the file open (and locked) so that every
            // change is flushed to it; a read-only one reads it once.
            let store = if writable {
                open_store(&db, true)?
            } else {
                load_store_for_queries(&db)?
            };
            attach_all(&store, &attach)?;
            let store: SharedStore = Arc::new(std::sync::RwLock::new(store));
            let state = ServeState {
                store: store.clone(),
                writable,
            };
            let addr: SocketAddr = format!("{}:{}", host, port)
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid address {}:{}: {}", host, port, e))?;

            let security = Arc::new(ServeSecurity {
                api_key,
                basic_auth,
                rate_limiter: rate_limit.map(RateLimiter::new),
                timeout: timeout.map(Duration::from_secs),
            });

            let metrics = Arc::new(mq_db::metrics::Metrics::new());
            let health = HealthState {
                metrics: metrics.clone(),
                writable,
                store: store.clone(),
                db: db.clone(),
                draining: Arc::new(AtomicBool::new(false)),
            };
            let draining = health.draining.clone();
            let app = Router::new()
                .route("/sql", post(serve_sql))
                .route("/mq", post(serve_mq))
                .route("/health", get(serve_health))
                .route(
                    "/documents",
                    axum::routing::put(serve_put_document).delete(serve_delete_document),
                )
                .with_state(state)
                .merge(
                    Router::new()
                        .route("/health/live", get(serve_live))
                        .route("/health/ready", get(serve_ready))
                        .route("/version", get(serve_version))
                        .route("/metrics", get(serve_metrics))
                        .with_state(health),
                )
                .layer(middleware::from_fn_with_state(security, serve_security))
                .layer(middleware::from_fn_with_state(
                    Arc::new(Observe {
                        metrics,
                        log_requests: matches!(log_format, LogFormat::Json),
                        slow: slow_query_ms.map(Duration::from_millis),
                    }),
                    serve_metrics_layer,
                ));

            let grace = Duration::from_secs(shutdown_timeout);
            let tls = tls_cert.is_some();
            let outcome = if let (Some(cert), Some(key)) = (tls_cert, tls_key) {
                let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to load TLS certificate/key: {}", e))?;
                let listener = std::net::TcpListener::bind(addr)
                    .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
                listener.set_nonblocking(true)?;
                announce(listener.local_addr()?, true);
                let handle = axum_server::Handle::new();
                let h = handle.clone();
                // When shutdown began, so that "did the grace period run out"
                // is measured from the signal, not from server start.
                let signalled_at = Arc::new(Mutex::new(None::<Instant>));
                let marker = signalled_at.clone();
                tokio::spawn(async move {
                    shutdown_signal().await;
                    *marker.lock().unwrap() = Some(Instant::now());
                    draining.store(true, Ordering::SeqCst);
                    h.graceful_shutdown(Some(grace));
                });
                let r = axum_server::from_tcp_rustls(listener, tls_config)?
                    .handle(handle)
                    .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e));
                let at = *signalled_at.lock().unwrap();
                r.map(|_| at.is_some_and(|t| t.elapsed() >= grace))
            } else {
                let listener = tokio::net::TcpListener::bind(&addr)
                    .await
                    .map_err(|e| anyhow::anyhow!("Cannot bind {}: {}", addr, e))?;
                announce(listener.local_addr()?, tls);
                let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
                let serve = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    draining.store(true, Ordering::SeqCst);
                    let _ = signalled_tx.send(());
                });
                let serve = std::future::IntoFuture::into_future(serve);
                tokio::pin!(serve);
                tokio::select! {
                    r = &mut serve => r.map(|_| false).map_err(|e| anyhow::anyhow!("{}", e)),
                    _ = async {
                        let _ = signalled_rx.await;
                        tokio::time::sleep(grace).await;
                    } => Ok(true),
                }
            };
            if outcome? {
                eprintln!(
                    "mq-db: running requests did not finish within {}s; exiting",
                    shutdown_timeout
                );
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

/// Print the bound address as the first stdout line, machine-readable, so a
/// supervisor can start with `--port 0`.
fn announce(addr: SocketAddr, tls: bool) {
    println!(
        "{}",
        serde_json::json!({"event": "listening", "addr": addr.to_string(), "tls": tls})
    );
    eprintln!(
        "mq-db listening on {}://{}",
        if tls { "https" } else { "http" },
        addr
    );
}

/// Resolves on SIGTERM or SIGINT (Ctrl-C on Windows).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// HTTP server security: auth, rate limiting, and request timeout

struct ServeSecurity {
    api_key: Option<String>,
    basic_auth: Option<String>,
    rate_limiter: Option<RateLimiter>,
    timeout: Option<Duration>,
}

/// Fixed-window per-IP rate limiter (1-second windows).
struct RateLimiter {
    windows: Mutex<HashMap<String, (u32, Instant)>>,
    limit_per_second: u32,
}

impl RateLimiter {
    fn new(limit_per_second: u32) -> Self {
        Self {
            windows: Mutex::new(HashMap::new()),
            limit_per_second,
        }
    }

    fn allow(&self, ip: &str) -> bool {
        let mut map = self.windows.lock().unwrap();
        let now = Instant::now();

        // Prune stale entries when the table grows large to prevent unbounded memory use.
        if map.len() > 10_000 {
            map.retain(|_, (_, ts)| now.duration_since(*ts) < Duration::from_secs(2));
        }

        let entry = map.entry(ip.to_string()).or_insert((0, now));

        if now.duration_since(entry.1) >= Duration::from_secs(1) {
            *entry = (1, now);
            true
        } else if entry.0 < self.limit_per_second {
            entry.0 += 1;
            true
        } else {
            false
        }
    }
}

async fn serve_security(
    State(security): State<Arc<ServeSecurity>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(limiter) = &security.rate_limiter
        && !limiter.allow(&addr.ip().to_string())
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, HeaderValue::from_static("1"))],
            "Too Many Requests",
        )
            .into_response();
    }

    let probe = matches!(request.uri().path(), "/health/live" | "/health/ready");
    if !probe
        && (security.api_key.is_some() || security.basic_auth.is_some())
        && !check_auth(&security, &request)
    {
        return auth_error_response(&security);
    }

    match security.timeout {
        Some(d) => match tokio::time::timeout(d, next.run(request)).await {
            Ok(resp) => resp,
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response(),
        },
        None => next.run(request).await,
    }
}

fn check_auth(security: &ServeSecurity, request: &Request) -> bool {
    if let Some(expected) = &security.api_key {
        if request
            .headers()
            .get("api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|k| k == expected)
        {
            return true;
        }

        if bearer_token(request)
            .as_deref()
            .is_some_and(|k| k == expected)
        {
            return true;
        }

        // API key configured but not matched; only continue to basic-auth if it is also set.
        if security.basic_auth.is_none() {
            return false;
        }
    }

    if let Some(expected) = &security.basic_auth {
        let provided = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic "))
            .and_then(|encoded| STANDARD.decode(encoded).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());

        return provided.as_deref() == Some(expected.as_str());
    }

    true
}

fn bearer_token(request: &Request) -> Option<String> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
}

fn auth_error_response(security: &ServeSecurity) -> Response {
    if security.basic_auth.is_some() {
        (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(r#"Basic realm="mq-db""#),
            )],
            "Unauthorized",
        )
            .into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    }
}

// HTTP server handlers

type SharedStore = Arc<std::sync::RwLock<DocumentStore>>;

#[derive(Clone)]
struct ServeState {
    store: SharedStore,
    writable: bool,
}

#[derive(Deserialize)]
struct SqlRequest {
    query: String,
}

#[derive(Deserialize)]
struct MqRequest {
    code: String,
}

type ApiResult = Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)>;

async fn serve_sql(State(state): State<ServeState>, Json(req): Json<SqlRequest>) -> ApiResult {
    let ServeState { store, writable } = state;
    let parsed = ParsedStatement::parse(&req.query).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    if parsed.modifies_data() && !writable {
        return Err(err(
            StatusCode::FORBIDDEN,
            "this server is read-only; start it with --writable to change data",
        ));
    }
    if parsed.touches_files() {
        return Err(err(
            StatusCode::FORBIDDEN,
            "reading or writing files (read_csv/read_json/read_markdown/COPY) is disabled over HTTP",
        ));
    }
    let out = tokio::task::spawn_blocking(move || {
        let guard = store.read().unwrap_or_else(|p| p.into_inner());
        SqlEngine::new(&guard).and_then(|engine| engine.deny_files().execute_parsed(&parsed))
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(out.to_json_value()))
}

async fn serve_mq(
    State(ServeState { store, .. }): State<ServeState>,
    Json(req): Json<MqRequest>,
) -> ApiResult {
    let results = tokio::task::spawn_blocking(move || {
        let guard = store.read().unwrap_or_else(|p| p.into_inner());
        MqEngine::eval_store(&req.code, &guard)
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(serde_json::json!({ "results": results })))
}

async fn serve_health(
    State(ServeState { store, .. }): State<ServeState>,
) -> Json<serde_json::Value> {
    Json(
        serde_json::json!({ "status": "ok", "documents": store.read().unwrap_or_else(|p| p.into_inner()).len() }),
    )
}

#[derive(Clone)]
struct HealthState {
    metrics: Arc<mq_db::metrics::Metrics>,
    writable: bool,
    store: SharedStore,
    db: PathBuf,
    draining: Arc<AtomicBool>,
}

/// Liveness: the process answers. No authentication.
async fn serve_live() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "live" }))
}

/// Readiness: the store is loaded (it always is once we listen) and we are not
/// shutting down. No authentication.
async fn serve_ready(State(h): State<HealthState>) -> (StatusCode, Json<serde_json::Value>) {
    if h.draining.load(Ordering::SeqCst) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "draining" })),
        )
    } else {
        (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ready" })),
        )
    }
}

/// Outermost layer: counts every request, including those refused by auth or
/// the rate limiter.
async fn serve_metrics_layer(
    State(obs): State<Arc<Observe>>,
    request: Request,
    next: Next,
) -> Response {
    let route = mq_db::metrics::route_label(request.uri().path());
    let trace = request
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(mq_db::accesslog::parse_traceparent);
    let started = Instant::now();
    obs.metrics.start();
    let response = next.run(request).await;
    let took = started.elapsed();
    let status = response.status().as_u16();
    obs.metrics.finish(route, status, took);

    let slow = matches!(route, "sql" | "mq") && obs.slow.is_some_and(|t| took >= t);
    if obs.log_requests || slow {
        let entry = mq_db::accesslog::Entry {
            route,
            status,
            took,
            trace: trace.as_ref(),
        };
        eprintln!(
            "{}",
            mq_db::accesslog::render(std::time::SystemTime::now(), &entry, slow)
        );
    }
    response
}

/// What the outermost layer needs to count and log a request.
struct Observe {
    metrics: Arc<mq_db::metrics::Metrics>,
    log_requests: bool,
    slow: Option<Duration>,
}

async fn serve_metrics(State(h): State<HealthState>) -> Response {
    let facts = mq_db::metrics::StoreFacts {
        version: env!("CARGO_PKG_VERSION"),
        store_format: mq_db::storage::page::FILE_VERSION,
        documents: h.store.read().unwrap_or_else(|p| p.into_inner()).len(),
        store_bytes: std::fs::metadata(&h.db).map(|m| m.len()).unwrap_or(0),
        writable: h.writable,
    };
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        h.metrics.render(&facts),
    )
        .into_response()
}

async fn serve_version(State(h): State<HealthState>) -> Json<serde_json::Value> {
    let store_bytes = std::fs::metadata(&h.db).map(|m| m.len()).unwrap_or(0);
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "store_format": mq_db::storage::page::FILE_VERSION,
        "store_bytes": store_bytes,
        "documents": h.store.read().unwrap_or_else(|p| p.into_inner()).len(),
    }))
}

#[derive(Deserialize)]
struct PutDocument {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct DocumentPath {
    path: String,
}

/// A document name is a relative path inside the store, never a file-system
/// location: no `..`, no root, no empty parts, no control characters.
fn valid_document_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() || path.len() > 1024 {
        return Err("path must be 1 to 1024 bytes".into());
    }
    if path.chars().any(char::is_control) || path.contains('\\') {
        return Err("path must not contain control characters or backslashes".into());
    }
    if path.starts_with('/')
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err("path must be relative, without '.', '..' or empty parts".into());
    }
    Ok(PathBuf::from(path))
}

fn require_writable(state: &ServeState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if state.writable {
        Ok(())
    } else {
        Err(err(
            StatusCode::FORBIDDEN,
            "this server is read-only; start it with --writable to change data",
        ))
    }
}

async fn serve_put_document(
    State(state): State<ServeState>,
    Json(req): Json<PutDocument>,
) -> ApiResult {
    require_writable(&state)?;
    let path = valid_document_path(&req.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let store = state.store;
    let (id, created) = tokio::task::spawn_blocking(move || {
        let mut guard = store.write().unwrap_or_else(|p| p.into_inner());
        guard.upsert_document(&path, &req.content)
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(
        serde_json::json!({ "path": req.path, "document_id": id, "created": created }),
    ))
}

async fn serve_delete_document(
    State(state): State<ServeState>,
    axum::extract::Query(q): axum::extract::Query<DocumentPath>,
) -> ApiResult {
    require_writable(&state)?;
    let path = valid_document_path(&q.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let store = state.store;
    let removed = tokio::task::spawn_blocking(move || {
        let mut guard = store.write().unwrap_or_else(|p| p.into_inner());
        guard.remove_document(&path)
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if removed {
        Ok(Json(serde_json::json!({ "path": q.path, "deleted": true })))
    } else {
        Err(err(StatusCode::NOT_FOUND, "no document with that path"))
    }
}

fn err(status: StatusCode, e: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": e.to_string() })))
}

fn digits(n: u32) -> usize {
    if n == 0 { 1 } else { n.ilog10() as usize + 1 }
}

/// Join mq results back into reconstructed Markdown, separated by blank lines.
/// Adjacent list items are kept together without a blank line between them.
fn mq_to_markdown(results: &[String]) -> String {
    let mut out = String::new();
    for (i, block) in results.iter().enumerate() {
        if i > 0 {
            let prev = &results[i - 1];
            let prev_is_list = prev.trim_start().starts_with("- ")
                || prev.trim_start().starts_with("* ")
                || prev
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
            let curr_is_list = block.trim_start().starts_with("- ")
                || block.trim_start().starts_with("* ")
                || block
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
            if prev_is_list && curr_is_list {
                out.push('\n');
            } else {
                out.push_str("\n\n");
            }
        }
        out.push_str(block);
    }
    out
}

/// Convert mq results (markdown block strings) to HTML.
fn mq_to_html(results: &[String]) -> String {
    let mut out = String::new();
    for block in results {
        out.push_str(&md_block_to_html(block));
        out.push('\n');
    }
    out
}

fn md_block_to_html(s: &str) -> String {
    let trimmed = s.trim();

    // Headings: # … ######
    for depth in (1u8..=6).rev() {
        let prefix = "#".repeat(depth as usize);
        if let Some(rest) = trimmed.strip_prefix(&prefix)
            && (rest.starts_with(' ') || rest.is_empty())
        {
            let text = html_escape(rest.trim());
            return format!("<h{depth}>{text}</h{depth}>");
        }
    }

    // Fenced code block
    if trimmed.starts_with("```") {
        let first_line = trimmed.lines().next().unwrap_or("");
        let lang = first_line.trim_start_matches('`').trim();
        let code: String = trimmed
            .lines()
            .skip(1)
            .take_while(|l| !l.trim_start().starts_with("```"))
            .collect::<Vec<_>>()
            .join("\n");
        let escaped = html_escape(&code);
        return if lang.is_empty() {
            format!("<pre><code>{escaped}</code></pre>")
        } else {
            format!("<pre><code class=\"language-{lang}\">{escaped}</code></pre>")
        };
    }

    // Blockquote
    if trimmed.starts_with("> ") {
        let inner = trimmed
            .lines()
            .map(|l| l.strip_prefix("> ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<blockquote><p>{}</p></blockquote>", html_escape(&inner));
    }

    // Horizontal rule
    if matches!(trimmed, "---" | "***" | "___") {
        return "<hr>".to_string();
    }

    // Unordered list
    if trimmed.lines().all(|l| {
        let l = l.trim();
        l.is_empty() || l.starts_with("- ") || l.starts_with("* ")
    }) && trimmed
        .lines()
        .any(|l| l.trim().starts_with("- ") || l.trim().starts_with("* "))
    {
        let items: String = trimmed
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let text = l.trim().trim_start_matches("- ").trim_start_matches("* ");
                format!("<li>{}</li>", html_escape(text))
            })
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<ul>\n{items}\n</ul>");
    }

    // Ordered list
    if trimmed.lines().all(|l| {
        let l = l.trim();
        l.is_empty() || l.chars().next().is_some_and(|c| c.is_ascii_digit())
    }) && trimmed
        .lines()
        .any(|l| l.trim().chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        let items: String = trimmed
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let text = l.trim().split_once(". ").map(|x| x.1).unwrap_or(l.trim());
                format!("<li>{}</li>", html_escape(text))
            })
            .collect::<Vec<_>>()
            .join("\n");
        return format!("<ol>\n{items}\n</ol>");
    }

    // Paragraph (default)
    format!("<p>{}</p>", html_escape(trimmed))
}

// REPL

/// Whether `sql` writes to Markdown files and so needs `--write-back`.
fn is_write_statement(sql: &str) -> bool {
    mq_db::sql::statement_needs_write_back(sql)
}

fn run_repl(
    mut store: DocumentStore,
    initial_mode: ReplMode,
    write_back: bool,
) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut mode = initial_mode;
    let session = DocumentStore::new_session_id();

    println!("mq-db  (.help for commands  .quit to exit)");
    println!(
        "mode: {}  (.mode mq | .mode sql){}\n",
        mode,
        if write_back { "  [write-back: on]" } else { "" }
    );

    loop {
        print!("{}> ", mode);
        std::io::stdout().flush()?;

        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => anyhow::bail!("Read error: {}", e),
        }
        let input = line.trim();

        if input.is_empty() {
            continue;
        }

        match input {
            ".quit" | ".exit" | "\\q" => break,
            ".help" => print_repl_help(),
            ".mode mq" => {
                mode = ReplMode::Mq;
                println!("→ mq mode");
            }
            ".mode sql" => {
                mode = ReplMode::Sql;
                println!("→ sql mode");
            }
            _ => match mode {
                ReplMode::Sql if !write_back && is_write_statement(input) => {
                    eprintln!(
                        "error: UPDATE/DELETE would write back to the source Markdown file; restart with --write-back to allow this."
                    );
                }
                ReplMode::Sql if write_back => match store.execute_sql_mut(input) {
                    Ok(out) => print!("{}", out.to_table()),
                    Err(e) => eprintln!("error: {}", e),
                },
                ReplMode::Sql => {
                    match SqlEngine::with_session(&store, session).and_then(|e| e.execute(input)) {
                        Ok(out) => print!("{}", out.to_table()),
                        Err(e) => eprintln!("error: {}", e),
                    }
                }
                ReplMode::Mq => match MqEngine::eval_store(input, &store) {
                    Ok(results) => {
                        if results.is_empty() {
                            println!("(no results)");
                        } else {
                            for r in results {
                                println!("{}", r);
                            }
                        }
                    }
                    Err(e) => eprintln!("error: {}", e),
                },
            },
        }
    }

    println!("bye");
    Ok(())
}

fn print_repl_help() {
    println!(
        r#"
  .mode sql    switch to SQL mode
  .mode mq     switch to mq mode
  .quit        exit

  SQL examples
    SELECT block_type, count(*) FROM blocks GROUP BY block_type;
    SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY pre;
    SELECT b.content FROM blocks b
      WHERE under(b.pre, b.post,
        (SELECT pre FROM blocks WHERE content = 'Architecture'),
        (SELECT post FROM blocks WHERE content = 'Architecture'));
    ATTACH DATABASE 'other.mq-db' AS other;
    SELECT * FROM blocks JOIN other.blocks o ON blocks.block_type = o.block_type;
    DETACH other;

  mq examples
    .h1
    .code
    select(.block_type == "heading")
"#
    );
}

#[cfg(test)]
mod serve_security_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use rstest::rstest;

    fn security(api_key: Option<&str>, basic_auth: Option<&str>) -> ServeSecurity {
        ServeSecurity {
            api_key: api_key.map(str::to_owned),
            basic_auth: basic_auth.map(str::to_owned),
            rate_limiter: None,
            timeout: None,
        }
    }

    fn basic_header(user: &str, pass: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("{user}:{pass}")))
    }

    #[test]
    fn auth_disabled_always_passes() {
        let sec = security(None, None);
        let req = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(check_auth(&sec, &req));
    }

    #[rstest]
    #[case(Some("api-key"), "secret", true)]
    #[case(Some("api-key"), "wrong", false)]
    #[case(None, "", false)]
    fn api_key_via_header(
        #[case] header_name: Option<&str>,
        #[case] header_value: &str,
        #[case] expected: bool,
    ) {
        let sec = security(Some("secret"), None);
        let mut builder = HttpRequest::builder();
        if let Some(name) = header_name {
            builder = builder.header(name, header_value);
        }
        let req = builder.body(Body::empty()).unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[rstest]
    #[case("secret", true)]
    #[case("wrong", false)]
    fn api_key_via_bearer(#[case] token: &str, #[case] expected: bool) {
        let sec = security(Some("secret"), None);
        let req = HttpRequest::builder()
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[rstest]
    #[case("admin", "pass", true)]
    #[case("admin", "wrong", false)]
    #[case("other", "pass", false)]
    fn basic_auth(#[case] user: &str, #[case] pass: &str, #[case] expected: bool) {
        let sec = security(None, Some("admin:pass"));
        let req = HttpRequest::builder()
            .header("authorization", basic_header(user, pass))
            .body(Body::empty())
            .unwrap();
        assert_eq!(check_auth(&sec, &req), expected);
    }

    #[test]
    fn basic_auth_no_header_rejected() {
        let sec = security(None, Some("admin:pass"));
        let req = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(!check_auth(&sec, &req));
    }

    #[test]
    fn api_key_and_basic_auth_either_grants_access() {
        let sec = security(Some("secret"), Some("admin:pass"));

        let via_key = HttpRequest::builder()
            .header("api-key", "secret")
            .body(Body::empty())
            .unwrap();
        assert!(check_auth(&sec, &via_key));

        let via_basic = HttpRequest::builder()
            .header("authorization", basic_header("admin", "pass"))
            .body(Body::empty())
            .unwrap();
        assert!(check_auth(&sec, &via_basic));

        let neither = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(!check_auth(&sec, &neither));
    }

    #[rstest]
    #[case(5, 5, 0)]
    #[case(5, 10, 5)]
    #[case(1, 3, 2)]
    #[case(10, 3, 0)]
    fn rate_limiter_same_window(
        #[case] limit: u32,
        #[case] requests: u32,
        #[case] expected_rejections: u32,
    ) {
        let limiter = RateLimiter::new(limit);
        let rejections = (0..requests)
            .filter(|_| !limiter.allow("127.0.0.1"))
            .count() as u32;
        assert_eq!(rejections, expected_rejections);
    }

    #[test]
    fn rate_limiter_different_ips_are_independent() {
        let limiter = RateLimiter::new(2);
        assert!(limiter.allow("1.2.3.4"));
        assert!(limiter.allow("1.2.3.4"));
        assert!(!limiter.allow("1.2.3.4"));

        assert!(limiter.allow("5.6.7.8"));
        assert!(limiter.allow("5.6.7.8"));
        assert!(!limiter.allow("5.6.7.8"));
    }

    #[test]
    fn rate_limiter_window_resets_after_one_second() {
        let limiter = RateLimiter::new(1);
        assert!(limiter.allow("127.0.0.1"));
        assert!(!limiter.allow("127.0.0.1"));

        {
            let mut map = limiter.windows.lock().unwrap();
            if let Some(entry) = map.get_mut("127.0.0.1") {
                entry.1 = Instant::now() - Duration::from_secs(2);
            }
        }
        assert!(limiter.allow("127.0.0.1"));
    }
}
