//! `SUMMARIZE <table | query>`: one row of statistics per column.

use super::engine::SqlEngine;
use super::output::QueryOutput;
use super::parsed::{Kind, ParsedStatement};
use super::value::{Value, ValueKey, value_key};
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::Statement;

const COLUMNS: [&str; 10] = [
    "column_name",
    "column_type",
    "min",
    "max",
    "unique",
    "avg",
    "top",
    "count",
    "null_count",
    "null_percentage",
];

/// The query `SUMMARIZE <target>` runs.
pub(super) fn summarize_query(target: &str) -> String {
    let target = target.trim();
    let upper = target.to_ascii_uppercase();

    if upper.starts_with("SELECT") || upper.starts_with("WITH") || target.starts_with('(') {
        target.to_string()
    } else {
        format!("SELECT * FROM {target}")
    }
}

impl SqlEngine<'_> {
    pub(super) fn exec_summarize(&self, target: &str) -> Result<QueryOutput, MqdbError> {
        let sql = summarize_query(target);
        let parsed = ParsedStatement::parse(&sql)?;
        let Kind::Sql(stmt, _) = &parsed.kind else {
            return Err(MqdbError::SqlExec(
                "SUMMARIZE expects a table or a SELECT".into(),
            ));
        };
        let Statement::Query(_) = stmt.as_ref() else {
            return Err(MqdbError::SqlExec(
                "SUMMARIZE expects a table or a SELECT".into(),
            ));
        };
        let out = self.execute_parsed(&parsed)?;
        Ok(QueryOutput {
            columns: COLUMNS.iter().map(|c| c.to_string()).collect(),
            rows: (0..out.columns.len())
                .map(|c| {
                    summarize_column(
                        &out.columns[c],
                        out.rows.iter().map(|r| r.get(c).unwrap_or(&Value::Null)),
                    )
                })
                .collect(),
        })
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Str(_) => "text",
        Value::Int(_) => "integer",
        Value::Float(_) => "double",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
    }
}

fn summarize_column<'v>(name: &str, values: impl Iterator<Item = &'v Value>) -> Vec<Value> {
    let mut count = 0i64;
    let mut nulls = 0i64;
    let mut min: Option<&Value> = None;
    let mut max: Option<&Value> = None;
    let mut freq: FxHashMap<ValueKey, (usize, &Value)> = FxHashMap::default();
    let mut types: Vec<&'static str> = Vec::new();
    let (mut sum, mut numeric) = (0.0, 0usize);

    for v in values {
        count += 1;

        if v.is_null() {
            nulls += 1;
            continue;
        }

        let t = type_name(v);

        if !types.contains(&t) {
            types.push(t);
        }

        if let Some(x) = matches!(v, Value::Int(_) | Value::Float(_))
            .then(|| v.as_f64())
            .flatten()
        {
            sum += x;
            numeric += 1;
        }
        if min.is_none_or(|m| v.sort_cmp(m).is_lt()) {
            min = Some(v);
        }

        if max.is_none_or(|m| v.sort_cmp(m).is_gt()) {
            max = Some(v);
        }

        freq.entry(value_key(v)).or_insert((0, v)).0 += 1;
    }

    let column_type = match types.as_slice() {
        [] => "null",
        [t] => t,
        _ if types.iter().all(|t| matches!(*t, "integer" | "double")) => "double",
        _ => "mixed",
    };
    // Ties go to the smallest value so the result does not depend on hashing.
    let top = freq
        .values()
        .max_by(|(n1, v1), (n2, v2)| n1.cmp(n2).then_with(|| v2.sort_cmp(v1)))
        .map(|(_, v)| (*v).clone());
    vec![
        Value::str(name),
        Value::str(column_type),
        min.cloned().unwrap_or(Value::Null),
        max.cloned().unwrap_or(Value::Null),
        Value::Int(freq.len() as i64),
        if numeric > 0 {
            Value::Float(sum / numeric as f64)
        } else {
            Value::Null
        },
        top.unwrap_or(Value::Null),
        Value::Int(count),
        Value::Int(nulls),
        Value::Float(if count == 0 {
            0.0
        } else {
            nulls as f64 * 100.0 / count as f64
        }),
    ]
}
