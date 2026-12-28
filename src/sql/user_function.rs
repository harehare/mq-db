//! Scalar functions that the application embedding the database registers.

use super::aggregate::is_aggregate_name;
use super::scalar::scalar_function;
use super::table_function::TableFunction;
use super::value::Value;
use super::window::is_window_only_name;
use crate::MqdbError;
use rustc_hash::FxHashMap;
use std::sync::Arc;

pub(super) type Body = Arc<dyn Fn(&[Value]) -> Value + Send + Sync>;

#[derive(Clone)]
pub(super) struct UserFunction {
    pub(super) args: usize,
    pub(super) body: Body,
}

/// By lowercase name.
pub(super) type Functions = Arc<FxHashMap<String, UserFunction>>;

/// The lowercase form of `name`, if a function may be registered under it.
pub(super) fn checked_name(name: &str) -> Result<String, MqdbError> {
    let name = name.to_ascii_lowercase();
    let identifier = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let taken = scalar_function(&name).is_some()
        || is_aggregate_name(&name)
        || is_window_only_name(&name)
        || TableFunction::from_name(&name).is_some();

    if !identifier || taken {
        return Err(MqdbError::SqlExec(format!(
            "'{name}' cannot name a function: use a new identifier"
        )));
    }

    Ok(name)
}
