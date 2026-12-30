//! # mq-db – Markdown-specialised Embedded Database
//!
//! `mq-db` treats Markdown documents as **structured, hierarchical databases**
//! rather than plain text. It builds on [`mq-markdown`]'s AST parser and
//! adds:
//!
//! * **Flat block storage with row-polymorphic properties** – every heading,
//!   paragraph, code block, list, table, and front-matter entry becomes a
//!   typed [`Block`] row with its own property bag.
//!
//! * **Interval index (Nested Set / Pre-Post Order)** – a section hierarchy
//!   derived from heading depth is encoded as `(pre, post)` integer pairs so
//!   that ancestor/descendant checks are `O(1)` integer comparisons.
//!
//! * **Zone Maps** – per-document statistics (max heading depth, heading
//!   contents, code languages) that let the query engine skip irrelevant
//!   documents before scanning their blocks.
//!
//! ## Quick Start
//!
//! ```rust
//! use mq_db::{DocumentStore, SqlEngine};
//!
//! let mut store = DocumentStore::new();
//! store.add_str("# Hello\n\n## Architecture\n\nDetails\n").unwrap();
//!
//! let engine = SqlEngine::new(&store).unwrap();
//! let out = engine
//!     .execute("SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY pre")
//!     .unwrap();
//!
//! assert_eq!(out.rows.len(), 2);
//! ```

pub mod accesslog;
pub mod backup;
pub mod block;
#[cfg(all(test, unix))]
mod crash_tests;
pub mod discover;
pub mod document;
#[cfg(feature = "embed")]
pub mod embed;
pub mod error;
pub mod export;
mod fsio;
pub mod index;
pub mod indexes;
pub mod metrics;
mod parallel;
mod platform;
pub mod search;
mod source_changes;
pub mod sql;
mod stats;
mod storage;
pub mod store;
#[cfg(feature = "tui")]
pub mod tui;
mod undo_journal;
pub mod vector;
mod wal;
#[cfg(feature = "watch")]
pub mod watch;

pub use block::DocumentId;
pub use document::Document;
pub use error::MqdbError;
pub use sql::{FromRow, FromValue, ParsedStatement, QueryLimits, QueryOutput, SqlEngine, Value};
pub use storage::page::Generation;
pub use store::{
    AutoVacuum, DatabaseAlias, DocumentChange, DocumentStore, MergeReport, ReindexReport,
    RevertReport, StoreStats,
};
pub use store::{OpenOptions, ReadOnlyStore, SqlTransaction};
pub use wal::Header as WalHeader;

/// For the `mq-db` program and this crate's tests; not a stable API.
#[doc(hidden)]
pub mod internal {
    pub use crate::storage::{Storage, page, same_file};

    pub mod wal {
        pub use crate::wal::{Groups, path_for, read_header};
    }
}
