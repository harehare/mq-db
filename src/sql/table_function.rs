//! The list of table functions.

use super::analysis::ident_value;
use sqlparser::ast::ObjectName;

/// A function that can stand in `FROM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TableFunction {
    VectorSearch,
    HybridSearch,
    ExportMarkdown,
    Chunks,
    ReadCsv,
    ReadJson,
    ReadMarkdown,
    JsonEach,
    GenerateSeries,
}

impl TableFunction {
    /// The function `name` calls. A schema prefix and quotes don't change it.
    pub(super) fn of(name: &ObjectName) -> Option<Self> {
        Self::from_name(&name.0.last().map(ident_value)?.to_lowercase())
    }

    /// The function called `name` (lowercase).
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "vector_search" => Self::VectorSearch,
            "hybrid_search" => Self::HybridSearch,
            "export_markdown" => Self::ExportMarkdown,
            "chunks" => Self::Chunks,
            "read_csv" => Self::ReadCsv,
            "read_json" => Self::ReadJson,
            "read_markdown" => Self::ReadMarkdown,
            "json_each" => Self::JsonEach,
            "generate_series" => Self::GenerateSeries,
            _ => return None,
        })
    }

    /// Whether its arguments may read the tables before it (see `expand_lateral`).
    pub(super) fn is_lateral(self) -> bool {
        matches!(self, Self::JsonEach | Self::GenerateSeries)
    }

    /// Whether it opens files, which a server connection may not.
    pub(super) fn reads_files(self) -> bool {
        matches!(self, Self::ReadCsv | Self::ReadJson | Self::ReadMarkdown)
    }
}
