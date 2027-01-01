//! Command-line definition (clap) and the entry point that dispatches it.

use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use mq_db::indexes::TokenizerKind;

use clap::Args;

use crate::open::MIGRATE_POLICY;

#[derive(Parser)]
#[command(
    name = "mq-db",
    about = "Markdown-specialised embedded database",
    version
)]
pub(crate) struct Cli {
    /// Never offer to migrate a store written in an older file format
    #[arg(long, global = true, conflicts_with = "yes")]
    pub(crate) no_migrate: bool,

    /// Migrate a store written in an older file format without asking (the
    /// original is kept as <db>.v<N>.bak)
    #[arg(long, global = true)]
    pub(crate) yes: bool,

    /// When migrating an older store, also replay a write-ahead log that only its
    /// header ties to the store (a commit a crash left unapplied). Implies
    /// migrating without asking; use only if the log belongs to this store.
    #[arg(long, global = true, conflicts_with = "no_migrate")]
    pub(crate) replay_legacy_wal: bool,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Index Markdown files and save to a .mq-db store file
    Index(IndexArgs),
    /// List all indexed documents
    List(ListArgs),
    /// Full-text search across all indexed blocks (shortcut for
    /// `sql "SELECT ... WHERE match(content, ...)"`)
    Find(FindArgs),
    /// Run a SQL query over the store
    Sql(SqlArgs),
    /// Interactive SQL REPL
    Repl(ReplArgs),
    /// Show store statistics
    Stats(StatsArgs),
    /// Verify a store file (superblocks, page checksums and references, indexes
    /// against documents, log) without modifying it; exits with status 1 if
    /// anything is wrong
    Check(CheckArgs),
    /// Copy the store to a backup directory as one consistent base backup
    /// (safe while a server has it open) and archive its write-ahead log;
    /// prints the result as JSON
    Backup(BackupArgs),
    /// List the base backups and archived logs in a backup directory (JSON)
    Backups(BackupsArgs),
    /// Rebuild a store from a backup directory into a new file, as of the
    /// latest archived commit or an earlier point; never touches the backups
    Restore(RestoreArgs),
    /// Manage the write-ahead log (<db>.wal)
    Wal(WalArgs),
    /// Make API keys for `serve --keys-file`
    Key(KeyArgs),
    /// Compact the store file, reclaiming dead space left by write-back
    /// edits, DROP TABLE/VIEW, and re-indexing changed files
    Vacuum(VacuumArgs),
    /// Create a branch of the store: a new store file that starts as the
    /// current state of this one without copying its pages. Changes to
    /// either do not affect the other; `vacuum` makes a branch standalone
    Branch(BranchArgs),
    /// Compute embeddings for blocks that have none yet, using an
    /// OpenAI-compatible `/embeddings` endpoint, and store them in a table
    /// for `cosine_similarity()` search. Re-running only embeds new or
    /// changed blocks.
    #[cfg(feature = "embed")]
    Embed(EmbedArgs),
    /// Show all blocks in a document
    Show(ShowArgs),
    /// Print a document rebuilt as Markdown (inline markup is not restored)
    Export(ExportArgs),
    /// Launch the interactive TUI
    Tui(TuiArgs),
    /// Start an HTTP server that accepts SQL and mq queries
    Serve(Box<ServeArgs>),
}

#[derive(Args)]
pub(crate) struct IndexArgs {
    /// Markdown files or directories to index
    #[arg(required = true)]
    pub(crate) paths: Vec<PathBuf>,

    /// Output store file (default: store.mq-db)
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) output: PathBuf,

    /// Recursively walk directories
    #[arg(short, long)]
    pub(crate) recursive: bool,

    /// Do not store source line/column spans (saves ~21 bytes per block)
    #[arg(long)]
    pub(crate) no_spans: bool,

    /// Full-text tokenizer for a new store (default: word). Ignored when
    /// --output already exists; its original choice, from the catalog,
    /// is used instead.
    #[arg(long, value_enum)]
    pub(crate) tokenizer: Option<TokenizerArg>,

    /// Remove catalogued documents whose path is no longer present in
    /// the indexed paths (only applies when --output already exists)
    #[arg(long)]
    pub(crate) prune: bool,

    /// After indexing, keep running and update the store as the files
    /// change. Holds the store's write lock, so no other writer (such as
    /// `serve --writable`) can use it meanwhile. Stop with Ctrl-C.
    #[cfg(feature = "watch")]
    #[arg(long)]
    pub(crate) watch: bool,

    /// Quiet time after the last change before --watch updates the store
    #[cfg(feature = "watch")]
    #[arg(long, default_value_t = 300, value_name = "MS", requires = "watch")]
    pub(crate) watch_debounce_ms: u64,
}

#[derive(Args)]
pub(crate) struct ListArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Output format
    #[arg(long, short = 'F', default_value = "table")]
    pub(crate) format: OutputFormat,
}

#[derive(Args)]
pub(crate) struct FindArgs {
    /// Search terms (e.g. "error handling")
    pub(crate) query: String,

    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Maximum number of results
    #[arg(short = 'n', long, default_value_t = 20)]
    pub(crate) limit: usize,

    /// Output format
    #[arg(long, short = 'F', default_value = "table")]
    pub(crate) format: OutputFormat,

    /// Rank by meaning instead of keywords. The query is embedded with
    /// the model `mq-db embed` used, so run that first.
    #[cfg(feature = "embed")]
    #[arg(long)]
    pub(crate) semantic: bool,

    /// Merge the keyword and meaning rankings. Needs `mq-db embed` too.
    #[cfg(feature = "embed")]
    #[arg(long, conflicts_with = "semantic")]
    pub(crate) hybrid: bool,

    /// Table `mq-db embed` stored the embeddings in (with --semantic or --hybrid)
    #[cfg(feature = "embed")]
    #[arg(long, default_value = "embeddings")]
    pub(crate) table: String,

    #[cfg(feature = "embed")]
    #[command(flatten)]
    pub(crate) api: EndpointArgs,
}

#[derive(Args)]
pub(crate) struct SqlArgs {
    /// SQL query string
    pub(crate) query: Option<String>,

    /// Path to .mq-db store file. Defaults to ./store.mq-db when it
    /// exists; otherwise the query runs on an empty in-memory store,
    /// which can still read files with read_markdown()/read_csv().
    #[arg(short, long)]
    pub(crate) db: Option<PathBuf>,

    /// Query these Markdown files directly instead of a store: a file,
    /// a directory or a glob such as 'docs/**/*.md'. Repeatable.
    #[arg(long, value_name = "PATH|GLOB", conflicts_with = "db")]
    pub(crate) files: Vec<String>,

    /// Read SQL from a file
    #[arg(short, long)]
    pub(crate) file: Option<PathBuf>,

    /// Output format
    #[arg(long, short = 'F', default_value = "table")]
    pub(crate) format: OutputFormat,

    /// Allow UPDATE/DELETE on `blocks` to write changes back to the
    /// source Markdown file (re-parsed in place). Without this flag,
    /// UPDATE/DELETE are rejected.
    #[arg(long)]
    pub(crate) write_back: bool,

    /// Attach another .mq-db store, queryable as <alias>.blocks etc.
    /// Format: PATH:ALIAS. Repeatable.
    #[arg(
        long,
        value_name = "PATH:ALIAS",
        env = "MQ_DB_ATTACH",
        value_delimiter = ','
    )]
    pub(crate) attach: Vec<String>,

    /// Only let SQL write files under this directory (`COPY ... TO` and
    /// write-back). Repeatable. Without it, any path can be written.
    #[arg(long = "allow-root", value_name = "DIR")]
    pub(crate) allow_roots: Vec<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ReplArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Allow UPDATE/DELETE on `blocks` to write changes back to the
    /// source Markdown file (re-parsed in place). Without this flag,
    /// UPDATE/DELETE are rejected.
    #[arg(long)]
    pub(crate) write_back: bool,

    /// Compact the store file automatically once it has doubled in size
    /// (and is over 8 MiB) after a write. Skipped when a write-ahead log
    /// is enabled.
    #[arg(long, env = "MQ_DB_AUTO_VACUUM")]
    pub(crate) auto_vacuum: bool,

    /// Attach another .mq-db store, queryable as <alias>.blocks etc.
    /// Format: PATH:ALIAS. Repeatable.
    #[arg(long, value_name = "PATH:ALIAS")]
    pub(crate) attach: Vec<String>,

    /// Only let SQL write files under this directory (`COPY ... TO` and
    /// write-back). Repeatable. Without it, any path can be written.
    #[arg(long = "allow-root", value_name = "DIR")]
    pub(crate) allow_roots: Vec<PathBuf>,
}

#[derive(Args)]
pub(crate) struct StatsArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Output format
    #[arg(long, value_enum, default_value_t = StatsFormat::Table)]
    pub(crate) format: StatsFormat,
}

#[derive(Args)]
pub(crate) struct CheckArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Output format
    #[arg(long, value_enum, default_value_t = StatsFormat::Table)]
    pub(crate) format: StatsFormat,
}

#[derive(Args)]
pub(crate) struct BackupArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Backup directory (created if missing)
    #[arg(long)]
    pub(crate) to: PathBuf,
}

#[derive(Args)]
pub(crate) struct BackupsArgs {
    /// Backup directory
    #[arg(long)]
    pub(crate) from: PathBuf,
}

#[derive(Args)]
pub(crate) struct RestoreArgs {
    /// Backup directory
    #[arg(long)]
    pub(crate) from: PathBuf,

    /// New store file to create (must not exist)
    #[arg(short, long)]
    pub(crate) output: PathBuf,

    /// Restore to the last commit at or before this time (RFC 3339,
    /// e.g. 2026-12-06T09:05:03Z)
    #[arg(long, conflicts_with = "to_generation")]
    pub(crate) to_time: Option<String>,

    /// Restore to this commit generation (generations restart after a
    /// vacuum; prefer --to-time when the directory holds several logs)
    #[arg(long)]
    pub(crate) to_generation: Option<u64>,
}

#[derive(Args)]
pub(crate) struct WalArgs {
    #[command(subcommand)]
    pub(crate) command: WalCommands,
}

#[derive(Args)]
pub(crate) struct KeyArgs {
    #[command(subcommand)]
    pub(crate) command: KeyCommands,
}

#[derive(Subcommand)]
pub(crate) enum KeyCommands {
    /// Make a random secret and the keys-file entry for it (JSON). The secret is
    /// shown once and not kept; put `entry` in the keys file and give the secret
    /// to whoever will call the server.
    New {
        /// Name of the key, shown in the request log
        #[arg(long)]
        id: String,
        /// What the key may do (comma-separated): read (queries), write
        /// (INSERT/UPDATE/DELETE), schema (CREATE/DROP/ALTER and the like),
        /// documents (PUT/DELETE /documents), metrics (/metrics and /version)
        #[arg(long, value_enum, value_delimiter = ',', required = true)]
        scopes: Vec<crate::serve::keys::Scope>,
        /// How long the key works, such as 12h or 90d. It never expires if omitted
        #[arg(long, value_name = "DURATION", value_parser = humantime::parse_duration)]
        expires_in: Option<std::time::Duration>,
    },
}

#[derive(Args)]
pub(crate) struct VacuumArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Take a base backup into this directory right after vacuuming (and
    /// archive the log). A vacuum starts a new write-ahead log timeline,
    /// which earlier backups cannot continue, so without a new base the
    /// commits made after it cannot be restored.
    #[arg(long, value_name = "DIR")]
    pub(crate) backup_to: Option<PathBuf>,
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(crate) struct BranchArgs {
    /// Path to the .mq-db store to branch from
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Path of the new branch file (must not exist)
    #[arg(long, value_name = "FILE", required = true)]
    pub(crate) to: Option<PathBuf>,

    /// Print the result as one JSON object, for a program to read. A merge
    /// that conflicts prints its conflicts as JSON and exits with status 2,
    /// where any other failure exits with 1
    #[arg(long, global = true)]
    pub(crate) json: bool,

    #[command(subcommand)]
    pub(crate) action: Option<BranchAction>,
}

#[derive(Subcommand)]
pub(crate) enum BranchAction {
    /// Discard the branch's commits: back to the base's newest commit, or
    /// with `--to-fork` to the commit it was cut from
    Reset {
        /// The branch file
        branch: PathBuf,

        /// Return to the fork point instead of the base's newest commit
        #[arg(long)]
        to_fork: bool,
    },
    /// Publish the branch's commits on its base. Only possible while the
    /// base has not committed since the branch was created
    Merge {
        /// The branch file
        branch: PathBuf,
    },
    /// Undo the newest merge of the branch by document path. A fast-forward
    /// merge cannot be reverted
    Revert {
        /// The branch file
        branch: PathBuf,
    },
}

#[cfg(feature = "embed")]
#[derive(Args)]
pub(crate) struct EmbedArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    #[command(flatten)]
    pub(crate) api: EndpointArgs,

    /// Embedding model name
    #[arg(
        long,
        env = "MQ_DB_EMBED_MODEL",
        default_value = "text-embedding-3-small"
    )]
    pub(crate) model: String,

    /// Table that holds the embeddings (content_hash, embedding, model)
    #[arg(long, default_value = "embeddings")]
    pub(crate) table: String,

    /// Texts per request
    #[arg(long, default_value_t = 64)]
    pub(crate) batch_size: usize,

    /// Requests in flight at once
    #[arg(long, default_value_t = 4)]
    pub(crate) concurrency: usize,

    /// Directory that keeps computed vectors by (model, dimensions, content
    /// hash), so --rebuild or a new store does not pay for them again
    #[arg(long, env = "MQ_DB_EMBED_CACHE")]
    pub(crate) cache_dir: Option<PathBuf>,

    /// Replace all stored embeddings, e.g. after changing model
    #[arg(long)]
    pub(crate) rebuild: bool,

    /// Do not build or refresh the hnsw index on the table
    #[arg(long)]
    pub(crate) no_index: bool,
}

#[derive(Args)]
pub(crate) struct ShowArgs {
    /// Document ID to show
    pub(crate) doc_id: u32,

    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,
}

#[derive(Args)]
pub(crate) struct ExportArgs {
    /// Document ID to export
    pub(crate) doc_id: u32,

    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Write to this file instead of stdout
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct TuiArgs {
    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db")]
    pub(crate) db: PathBuf,

    /// Only let SQL write files under this directory (`COPY ... TO` and
    /// write-back). Repeatable. Without it, any path can be written.
    #[arg(long = "allow-root", value_name = "DIR")]
    pub(crate) allow_roots: Vec<PathBuf>,
}

/// Longest timeout taken, a year: adding a much longer one to a clock overflows.
const MAX_SECONDS: u64 = 365 * 86_400;

fn nonzero_seconds(s: &str) -> Result<std::num::NonZeroU64, String> {
    let seconds: std::num::NonZeroU64 = s.parse().map_err(|e| format!("{e}"))?;

    if seconds.get() > MAX_SECONDS {
        return Err(format!("must be at most {MAX_SECONDS}"));
    }

    Ok(seconds)
}

#[derive(Args)]
pub(crate) struct ServeArgs {
    /// Compact the store file automatically once it has doubled in size
    /// (and is over 8 MiB) after a write. Skipped when a write-ahead log
    /// is enabled.
    #[arg(long, env = "MQ_DB_AUTO_VACUUM")]
    pub(crate) auto_vacuum: bool,

    /// Keep the store in step with the Markdown files at this path (a file
    /// or directory, repeatable), written as it was given to `index`. Needs
    /// --writable.
    #[cfg(feature = "watch")]
    #[arg(long, value_name = "PATH", requires = "writable")]
    pub(crate) watch: Vec<PathBuf>,

    /// Also watch the subdirectories of --watch directories
    #[cfg(feature = "watch")]
    #[arg(long, requires = "watch")]
    pub(crate) watch_recursive: bool,

    /// Quiet time after the last change before --watch updates the store
    #[cfg(feature = "watch")]
    #[arg(long, default_value_t = 300, value_name = "MS", requires = "watch")]
    pub(crate) watch_debounce_ms: u64,

    /// Path to .mq-db store file
    #[arg(short, long, default_value = "store.mq-db", env = "MQ_DB_DB")]
    pub(crate) db: PathBuf,

    /// Host to listen on
    #[arg(long, default_value = "127.0.0.1", env = "MQ_DB_HOST")]
    pub(crate) host: String,

    /// Port to listen on (0 picks a free port; the chosen address is printed
    /// as a JSON line on stdout)
    #[arg(short, long, default_value_t = 7878, env = "MQ_DB_PORT")]
    pub(crate) port: u16,

    /// Host name that requests may use besides `localhost` and IP addresses
    /// (repeatable, or separated by commas). Others get a 403. Without it, names
    /// are checked only on a loopback address without authentication.
    #[arg(
        long,
        value_name = "NAME",
        env = "MQ_DB_ALLOW_HOST",
        value_delimiter = ','
    )]
    pub(crate) allow_host: Vec<String>,

    /// Request timeout in seconds
    #[arg(long, env = "MQ_DB_TIMEOUT", value_parser = clap::value_parser!(u64).range(..=MAX_SECONDS))]
    pub(crate) timeout: Option<u64>,

    /// Close a connection that takes longer than this many seconds to send
    /// its request headers, or stays idle that long between requests
    #[arg(long, default_value = "30", env = "MQ_DB_HEADER_READ_TIMEOUT", value_parser = nonzero_seconds)]
    pub(crate) header_read_timeout: std::num::NonZeroU64,

    /// Return 408 if a request body takes longer than this many seconds to arrive
    #[arg(long, default_value = "30", env = "MQ_DB_BODY_READ_TIMEOUT", value_parser = nonzero_seconds)]
    pub(crate) body_read_timeout: std::num::NonZeroU64,

    /// Largest request body accepted, in bytes
    #[arg(long, default_value = "2097152", env = "MQ_DB_MAX_BODY_BYTES")]
    pub(crate) max_body_bytes: std::num::NonZeroUsize,

    /// Most connections open at once; further ones are closed immediately
    #[arg(long, default_value = "512", env = "MQ_DB_MAX_CONNECTIONS")]
    pub(crate) max_connections: std::num::NonZeroU16,

    /// Most `/sql` statements to run at once; the rest wait their turn
    /// [default: unlimited]
    #[arg(long, env = "MQ_DB_MAX_CONCURRENT_QUERIES")]
    pub(crate) max_concurrent_queries: Option<std::num::NonZeroU16>,

    /// Most rows a join, UNNEST or recursive CTE may produce in `/sql`
    /// [default: unlimited]
    #[arg(long, env = "MQ_DB_MAX_INTERMEDIATE_ROWS")]
    pub(crate) max_intermediate_rows: Option<std::num::NonZeroUsize>,

    /// Most bytes of text a `/sql` statement may build and hold, or return
    #[arg(long, default_value = "268435456", env = "MQ_DB_MAX_RESULT_BYTES")]
    pub(crate) max_result_bytes: std::num::NonZeroUsize,

    /// Rate limit: max requests per second per IP
    #[arg(long, env = "MQ_DB_RATE_LIMIT")]
    pub(crate) rate_limit: Option<u32>,

    /// Allow statements that change data (CREATE/DROP TABLE, INSERT, UPDATE,
    /// DELETE on your own tables) and keep them across restarts. Without
    /// this flag the server is read-only. Holds the store's write lock.
    #[arg(long, env = "MQ_DB_WRITABLE")]
    pub(crate) writable: bool,

    /// Most documents a read-only server keeps in memory. Others are read
    /// from the file when a query needs them, so a full scan of a larger
    /// store reads from the file each time. Ignored with --writable, which
    /// loads everything.
    #[arg(long, default_value = "4096", env = "MQ_DB_DOC_CACHE")]
    pub(crate) doc_cache: std::num::NonZeroUsize,

    /// Log one JSON line per request to stderr (with the caller's
    /// `traceparent` trace id). The SQL text is never logged.
    #[arg(long, value_enum, default_value_t = LogFormat::Off, env = "MQ_DB_LOG_FORMAT")]
    pub(crate) log_format: LogFormat,

    /// Also log (as a warning, in JSON) every /sql request that
    /// takes at least this many milliseconds, whatever --log-format is
    #[arg(long, env = "MQ_DB_SLOW_QUERY_MS")]
    pub(crate) slow_query_ms: Option<u64>,

    /// On SIGTERM/SIGINT stop accepting connections and wait up to this many
    /// seconds for running requests; exit with status 1 if they do not finish
    #[arg(long, default_value_t = 30, env = "MQ_DB_SHUTDOWN_TIMEOUT", value_parser = clap::value_parser!(u64).range(..=MAX_SECONDS))]
    pub(crate) shutdown_timeout: u64,

    /// Required API key (via Api-Key header or Authorization: Bearer <key>)
    #[arg(long, env = "MQ_DB_API_KEY", hide_env_values = true)]
    pub(crate) api_key: Option<String>,

    /// A second API key that can only read: it may run SELECT-like queries but not change
    /// data (SQL writes, PUT/DELETE /documents). Needs --api-key.
    #[arg(
        long,
        env = "MQ_DB_READ_API_KEY",
        hide_env_values = true,
        requires = "api_key"
    )]
    pub(crate) read_api_key: Option<String>,

    /// JSON file of API keys, each with an id, the SHA-256 of its secret and the scopes it
    /// grants (read, write, schema, documents, metrics). Reloaded on SIGHUP. Make entries
    /// with `mq-db key new`.
    #[arg(long, env = "MQ_DB_KEYS_FILE", value_name = "PATH")]
    pub(crate) keys_file: Option<PathBuf>,

    /// Required Basic auth credentials in user:password format
    #[arg(long, env = "MQ_DB_BASIC_AUTH", hide_env_values = true)]
    pub(crate) basic_auth: Option<String>,

    /// Path to TLS certificate file (PEM); requires --tls-key
    #[arg(long, requires = "tls_key", env = "MQ_DB_TLS_CERT")]
    pub(crate) tls_cert: Option<PathBuf>,

    /// Path to TLS private key file (PEM); requires --tls-cert
    #[arg(long, requires = "tls_cert", env = "MQ_DB_TLS_KEY")]
    pub(crate) tls_key: Option<PathBuf>,

    /// PEM file of CA certificates; clients must present a certificate signed by one of them
    /// (mutual TLS). Requires --tls-cert. The certificate, key and CA are reloaded on SIGHUP.
    #[arg(
        long,
        requires = "tls_cert",
        env = "MQ_DB_TLS_CLIENT_CA",
        value_name = "PATH"
    )]
    pub(crate) tls_client_ca: Option<PathBuf>,

    /// Attach another .mq-db store, queryable as <alias>.blocks etc.
    /// Format: PATH:ALIAS. Repeatable.
    #[arg(long, value_name = "PATH:ALIAS")]
    pub(crate) attach: Vec<String>,
}

/// CLI-facing mirror of [`TokenizerKind`] (`clap::ValueEnum` needs a local type).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum TokenizerArg {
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
pub(crate) struct EndpointArgs {
    /// Base URL of the embeddings API (`/embeddings` is appended), e.g.
    /// http://localhost:11434/v1 for Ollama
    #[arg(
        long,
        env = "MQ_DB_EMBED_ENDPOINT",
        hide_env_values = true,
        default_value = "https://api.openai.com/v1"
    )]
    pub(crate) endpoint: String,

    /// Environment variable holding the API key (not needed for local
    /// servers). The key is never taken from the command line.
    #[arg(long, default_value = "OPENAI_API_KEY")]
    pub(crate) api_key_env: String,

    /// Ask the model for vectors of this size, if it supports that
    #[arg(long)]
    pub(crate) dimensions: Option<usize>,
}

#[cfg(feature = "embed")]
impl EndpointArgs {
    pub(crate) fn config(&self, model: String) -> mq_db::embed::EmbedConfig {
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
pub(crate) enum WalCommands {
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
pub(crate) enum LogFormat {
    /// No per-request log (default)
    Off,
    /// One JSON object per line on stderr
    Json,
}

#[derive(Clone, Copy, ValueEnum, Debug)]
pub(crate) enum StatsFormat {
    /// Human-readable summary (default)
    Table,
    /// One JSON object, for scripts and monitoring
    Json,
}

#[derive(Clone, ValueEnum, Debug, Default)]
pub(crate) enum OutputFormat {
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

/// Parses the command line and runs the subcommand.
pub(crate) async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // clap checks conflicts before merging global flags, so flags on opposite
    // sides of the subcommand slip past `conflicts_with`.
    if cli.no_migrate && (cli.yes || cli.replay_legacy_wal) {
        let other = if cli.replay_legacy_wal {
            "--replay-legacy-wal"
        } else {
            "--yes"
        };
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("the argument '--no-migrate' cannot be used with '{other}'"),
            )
            .exit();
    }

    MIGRATE_POLICY.store(
        if cli.yes || cli.replay_legacy_wal {
            2
        } else if cli.no_migrate {
            1
        } else {
            0
        },
        std::sync::atomic::Ordering::SeqCst,
    );
    crate::open::REPLAY_LEGACY_WAL
        .store(cli.replay_legacy_wal, std::sync::atomic::Ordering::SeqCst);
    crate::commands::run(cli.command).await
}
