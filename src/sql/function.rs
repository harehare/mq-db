//! Helpers for reading a parsed function call.

use super::analysis::ident_value;
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments};

pub(super) fn function_name(f: &Function) -> &str {
    f.name.0.last().map(ident_value).unwrap_or("")
}

pub(super) fn args(f: &Function) -> Vec<&FunctionArg> {
    match &f.args {
        FunctionArguments::List(list) => list.args.iter().collect(),
        _ => Vec::new(),
    }
}

pub(super) fn arg_expr(f: &Function, i: usize) -> Option<&Expr> {
    match args(f).get(i)? {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    }
}

/// The positional expression arguments of `f`; other argument kinds are skipped.
pub(super) fn function_arg_exprs(f: &Function) -> impl Iterator<Item = &Expr> {
    let args = match &f.args {
        FunctionArguments::List(al) => al.args.as_slice(),
        _ => &[],
    };
    args.iter().filter_map(|a| match a {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    })
}
