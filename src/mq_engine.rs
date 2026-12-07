//! mq query engine integration for mq-db.
//!
//! Provides [`MqEngine`] which runs [`mq-lang`] programs against Markdown
//! files on disk or against file-backed documents in a [`DocumentStore`].
//!
//! # Example
//!
//! ```rust,no_run
//! use mq_db::mq_engine::MqEngine;
//! use std::path::Path;
//!
//! // Run an mq program against a file
//! let results = MqEngine::eval_files(".h1", &[Path::new("README.md")]).unwrap();
//! for r in &results {
//!     println!("{}", r);
//! }
//! ```

use std::path::Path;

use mq_lang::{DefaultEngine, parse_markdown_input};

use crate::{DocumentStore, MqdbError};

/// Thin wrapper around [`mq_lang::DefaultEngine`] for evaluating mq programs
/// over Markdown content.
pub struct MqEngine;

impl MqEngine {
    /// Run an mq program against one or more files on disk.
    ///
    /// Each file is parsed independently; results from all files are
    /// concatenated in order.
    ///
    /// # Errors
    ///
    /// Returns [`MqdbError::Io`] if a file cannot be read,
    /// [`MqdbError::Mq`] if parsing or evaluation fails.
    pub fn eval_files(code: &str, paths: &[&Path]) -> Result<Vec<String>, MqdbError> {
        let mut contents = Vec::with_capacity(paths.len());
        for path in paths {
            contents.push(std::fs::read_to_string(path)?);
        }
        Self::eval_contents(code, &contents)
    }

    fn eval_contents(code: &str, contents: &[String]) -> Result<Vec<String>, MqdbError> {
        let mut engine = DefaultEngine::default();
        engine.load_builtin_module();

        let mut results = Vec::new();
        for content in contents {
            let input = parse_markdown_input(content).map_err(|e| MqdbError::Mq(e.to_string()))?;
            let output = engine
                .eval(code, input.into_iter())
                .map_err(|e| MqdbError::Mq(e.to_string()))?;
            for v in output.compact() {
                results.push(v.to_string());
            }
        }
        Ok(results)
    }

    /// Like [`eval_store`](Self::eval_store) but only for documents whose file
    /// still holds the bytes the store indexed. For callers that take the
    /// program from a remote client: it never reads a file the store did not
    /// index.
    pub fn eval_store_indexed(code: &str, store: &DocumentStore) -> Result<Vec<String>, MqdbError> {
        let contents: Vec<String> = store
            .verified_file_contents()
            .into_iter()
            .map(|(_, c)| c)
            .collect();
        Self::eval_contents(code, &contents)
    }

    /// Run an mq program against all file-backed documents in a store.
    ///
    /// The program reads the files at the documents' paths, not the stored
    /// blocks. Documents without a path (added via
    /// [`DocumentStore::add_str`]) and documents whose file no longer exists
    /// (such as ones added over HTTP) are silently skipped.
    pub fn eval_store(code: &str, store: &DocumentStore) -> Result<Vec<String>, MqdbError> {
        let paths: Vec<&Path> = store
            .documents()
            .iter()
            .filter_map(|d| d.path.as_deref())
            .filter(|p| p.exists())
            .collect();
        Self::eval_files(code, &paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_store_skips_documents_whose_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.md");
        std::fs::write(&there, "# Here\n").unwrap();
        let mut store = DocumentStore::new();
        store.add_file(&there).unwrap();
        store
            .upsert_document(Path::new("never-on-disk.md"), "# Virtual\n")
            .unwrap();
        store.add_str("# No path\n").unwrap();
        let out = MqEngine::eval_store(".h1", &store).unwrap();
        assert_eq!(out, vec!["# Here".to_string()]);
    }

    #[test]
    fn eval_store_indexed_never_reads_a_file_the_store_did_not_index() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret.md");
        std::fs::write(&secret, "# Secret\n").unwrap();
        let mut store = DocumentStore::new();
        store.upsert_document(&secret, "# Uploaded\n").unwrap();
        let out = MqEngine::eval_store_indexed(".h1", &store).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn eval_store_indexed_reads_an_unchanged_indexed_file() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.md");
        std::fs::write(&there, "# Here\n").unwrap();
        let mut store = DocumentStore::new();
        store.reindex_paths(&[there], false).unwrap();
        let out = MqEngine::eval_store_indexed(".h1", &store).unwrap();
        assert_eq!(out, vec!["# Here".to_string()]);
    }

    #[test]
    fn eval_files_still_reports_a_missing_file() {
        let err = MqEngine::eval_files(".h1", &[Path::new("/no/such/file.md")]).unwrap_err();
        assert!(matches!(err, MqdbError::Io(_)));
    }
}
