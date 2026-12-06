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
        let mut engine = DefaultEngine::default();
        engine.load_builtin_module();

        let mut results = Vec::new();
        for path in paths {
            let content = std::fs::read_to_string(path)?;
            let input = parse_markdown_input(&content).map_err(|e| MqdbError::Mq(e.to_string()))?;
            let output = engine
                .eval(code, input.into_iter())
                .map_err(|e| MqdbError::Mq(e.to_string()))?;
            for v in output.compact() {
                results.push(v.to_string());
            }
        }
        Ok(results)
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
    fn eval_files_still_reports_a_missing_file() {
        let err = MqEngine::eval_files(".h1", &[Path::new("/no/such/file.md")]).unwrap_err();
        assert!(matches!(err, MqdbError::Io(_)));
    }
}
