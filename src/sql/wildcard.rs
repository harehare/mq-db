//! `*` and `t.*` in a SELECT list, with their `EXCLUDE`.

use super::column::{Column, ColumnRef};
use crate::MqdbError;
use sqlparser::ast::{ExcludeSelectItem, SelectItem, SelectItemQualifiedWildcardKind};

pub(super) struct Wildcard<'a> {
    /// The `t` of `t.*`.
    table: Option<&'a str>,
    excluded: Vec<ColumnRef<'a>>,
}

impl<'a> Wildcard<'a> {
    /// `item` must be a wildcard; any other one is read as a plain `*`.
    pub(super) fn of(item: &'a SelectItem) -> Self {
        let (table, options) = match item {
            SelectItem::Wildcard(options) => (None, Some(options)),
            SelectItem::QualifiedWildcard(kind, options) => (
                match kind {
                    SelectItemQualifiedWildcardKind::ObjectName(name) => {
                        ColumnRef::of_object(name).map(|table| table.name)
                    }
                    SelectItemQualifiedWildcardKind::Expr(_) => Some(""),
                },
                Some(options),
            ),
            _ => (None, None),
        };
        let excluded = match options.and_then(|o| o.opt_exclude.as_ref()) {
            Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
            Some(ExcludeSelectItem::Multiple(names)) => names,
            None => &[],
        };

        Self {
            table,
            excluded: excluded.iter().filter_map(ColumnRef::of_object).collect(),
        }
    }

    /// The places in `columns` it expands to.
    pub(super) fn positions(&self, columns: &[Column]) -> Vec<usize> {
        (0..columns.len())
            .filter(|&i| {
                let column = &columns[i];
                self.covers(column) && !self.excluded.iter().any(|name| column.matches(*name))
            })
            .collect()
    }

    /// Whether it shows `column`, but for `EXCLUDE`.
    fn covers(&self, column: &Column) -> bool {
        match self.table {
            Some(table) => column.is_from(table) && !column.is_unlisted(),
            None => !column.is_hidden(),
        }
    }

    /// Rejects a table that no column comes from, and an excluded name that
    /// means none of the columns shown.
    pub(super) fn validate(&self, columns: &[Column]) -> Result<(), MqdbError> {
        if let Some(table) = self.table
            && !columns.iter().any(|c| c.is_from(table))
        {
            return Err(MqdbError::SqlExec(format!("unknown table: {table}")));
        }

        let unknown = self
            .excluded
            .iter()
            .find(|name| !columns.iter().any(|c| self.covers(c) && c.matches(**name)));

        match unknown {
            Some(name) => Err(MqdbError::SqlExec(format!("unknown column: {name}"))),
            None => Ok(()),
        }
    }
}
