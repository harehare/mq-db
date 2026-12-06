//! `COPY (query) TO 'file'` and `COPY table TO 'file'`.

use super::engine::SqlEngine;
use super::output::QueryOutput;
use super::parsed::{Kind, ParsedStatement};
use super::value::Value;
use crate::MqdbError;
use sqlparser::ast::{CopyOption, CopySource, CopyTarget, Statement};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Csv,
    Tsv,
    Json,
    Ndjson,
    Markdown,
    Html,
}

impl Format {
    fn parse(name: &str) -> Result<Self, MqdbError> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "csv" => Format::Csv,
            "tsv" => Format::Tsv,
            "json" => Format::Json,
            "ndjson" | "jsonl" => Format::Ndjson,
            "md" | "markdown" => Format::Markdown,
            "html" => Format::Html,
            other => {
                return Err(MqdbError::SqlExec(format!(
                    "COPY: unknown format '{other}' (csv, tsv, json, ndjson, markdown, html)"
                )));
            }
        })
    }

    fn from_extension(path: &str) -> Self {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        Format::parse(ext).unwrap_or(Format::Csv)
    }
}

/// Whether `stmt` writes a file on the machine running mq-db.
pub(super) fn writes_files(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Copy {
            to: true,
            target: CopyTarget::File { .. },
            ..
        }
    )
}

impl SqlEngine<'_> {
    pub(super) fn exec_copy(
        &self,
        source: &CopySource,
        to: bool,
        target: &CopyTarget,
        options: &[CopyOption],
    ) -> Result<QueryOutput, MqdbError> {
        if !to {
            return Err(MqdbError::SqlExec(
                "COPY ... FROM is not supported; query files with read_csv(), read_json() or read_markdown()"
                    .into(),
            ));
        }
        let out = match source {
            CopySource::Query(q) => self.exec_query(q)?,
            CopySource::Table {
                table_name,
                columns,
            } => {
                let cols = if columns.is_empty() {
                    "*".to_string()
                } else {
                    columns
                        .iter()
                        .map(|c| c.value.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let parsed = ParsedStatement::parse(&format!("SELECT {cols} FROM {table_name}"))?;
                let Kind::Sql(stmt, _) = &parsed.kind else {
                    unreachable!("a SELECT is never a meta command");
                };
                let Statement::Query(q) = stmt.as_ref() else {
                    unreachable!("parsed a SELECT");
                };
                self.exec_query(q)?
            }
        };
        let path = match target {
            CopyTarget::Stdout => return Ok(out),
            CopyTarget::File { filename } => filename,
            CopyTarget::Stdin | CopyTarget::Program { .. } => {
                return Err(MqdbError::SqlExec(
                    "COPY ... TO supports a file path or STDOUT".into(),
                ));
            }
        };

        let mut format = Format::from_extension(path);
        let mut header = true;
        for option in options {
            match option {
                CopyOption::Format(name) => format = Format::parse(&name.value)?,
                CopyOption::Header(h) => header = *h,
                CopyOption::Delimiter('\t') => format = Format::Tsv,
                CopyOption::Delimiter(',') => format = Format::Csv,
                other => {
                    return Err(MqdbError::SqlExec(format!(
                        "COPY: unsupported option {other}"
                    )));
                }
            }
        }

        let text = match format {
            Format::Csv => out.to_csv(),
            Format::Tsv => out.to_tsv(),
            Format::Json => out.to_json(),
            Format::Ndjson => out.to_ndjson(),
            Format::Markdown => out.to_markdown_table(),
            Format::Html => out.to_html_table(),
        };
        let text = if header || !matches!(format, Format::Csv | Format::Tsv) {
            text
        } else {
            text.split_once('\n')
                .map_or(String::new(), |(_, rest)| rest.to_string())
        };
        std::fs::write(path, text)
            .map_err(|e| MqdbError::SqlExec(format!("COPY: cannot write {path}: {e}")))?;
        Ok(QueryOutput {
            columns: vec!["rows".to_string()],
            rows: vec![vec![Value::Int(out.rows.len() as i64)]],
        })
    }
}
