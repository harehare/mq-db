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

/// A call that a statement makes, to check against the engine that runs it.
#[derive(Debug, Clone)]
pub(super) struct CalledFunction {
    pub(super) name: String,
    pub(super) args: usize,
}

impl CalledFunction {
    pub(super) fn check(&self, functions: &Functions) -> Result<(), MqdbError> {
        let Self { name, args } = self;

        match functions.get(name) {
            Some(f) if f.args == *args => Ok(()),
            Some(f) => Err(MqdbError::SqlExec(format!(
                "unsupported: {name}() called with {args} argument(s), which takes {} argument(s)",
                f.args
            ))),
            None => Err(MqdbError::SqlExec(format!(
                "unsupported: function {name}()"
            ))),
        }
    }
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
