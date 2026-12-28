//! Columns of a row, and references to them. The qualifier and the name stay
//! apart, as either may hold a dot.

use super::analysis::ident_value;
use sqlparser::ast::{Expr, Ident, ObjectName};
use std::fmt;
use std::sync::Arc;

/// The schema shared by every row of a relation.
pub(super) type Columns = Arc<[Column]>;

/// A column of a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Column {
    /// The `FROM` item it comes from. A merged `USING` key has none.
    qualifier: Option<Arc<str>>,
    name: Arc<str>,
    /// Left out of a bare `*`.
    hidden: bool,
    /// Left out of `t.*` too.
    unlisted: bool,
}

impl Column {
    pub(super) fn bare(name: &str) -> Self {
        Self {
            qualifier: None,
            name: name.into(),
            hidden: false,
            unlisted: false,
        }
    }

    /// A column the engine adds for itself.
    pub(super) fn internal(name: &str) -> Self {
        Self::bare(name).hide()
    }

    pub(super) fn hide(self) -> Self {
        Self {
            hidden: true,
            ..self
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Read only by name, as no `*` shows it.
    pub(super) fn unlist(self) -> Self {
        Self {
            unlisted: true,
            ..self.hide()
        }
    }

    pub(super) fn is_unlisted(&self) -> bool {
        self.unlisted
    }

    pub(super) fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub(super) fn is_named(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    pub(super) fn is_from(&self, qualifier: &str) -> bool {
        self.qualifier
            .as_deref()
            .is_some_and(|q| same_qualifier(q, qualifier))
    }

    pub(super) fn is_qualified(&self) -> bool {
        self.qualifier.is_some()
    }

    /// Whether `path` is the qualifier and the name with a dot between.
    fn is_path(&self, path: &str) -> bool {
        path.len()
            .checked_sub(self.name.len() + 1)
            .and_then(|at| Some((path.get(..at)?, path.get(at..)?.strip_prefix('.')?)))
            .is_some_and(|(qualifier, name)| self.is_from(qualifier) && self.is_named(name))
    }

    /// Whether `name` in an `EXCLUDE` list means this column.
    pub(super) fn matches(&self, name: ColumnRef) -> bool {
        self.is_named(name.name) && name.qualifier.is_none_or(|q| self.is_from(q))
    }

    /// An expression that reads this column.
    pub(super) fn to_expr(&self) -> Expr {
        let name = Ident::new(&*self.name);

        match &self.qualifier {
            Some(qualifier) => Expr::CompoundIdentifier(vec![Ident::new(&**qualifier), name]),
            None => Expr::Identifier(name),
        }
    }
}

fn same_qualifier(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

/// `names` as columns of the `FROM` item `qualifier`.
pub(super) fn qualified_columns<S: AsRef<str>>(
    qualifier: &str,
    names: impl IntoIterator<Item = S>,
) -> Columns {
    let qualifier: Arc<str> = qualifier.into();

    names
        .into_iter()
        .map(|name| Column {
            qualifier: Some(Arc::clone(&qualifier)),
            name: name.as_ref().into(),
            hidden: false,
            unlisted: false,
        })
        .collect()
}

/// A column as an expression names it.
#[derive(Clone, Copy, Debug)]
pub(super) struct ColumnRef<'a> {
    pub(super) qualifier: Option<&'a str>,
    pub(super) name: &'a str,
}

impl<'a> ColumnRef<'a> {
    pub(super) fn bare(name: &'a str) -> Self {
        Self {
            qualifier: None,
            name,
        }
    }

    /// The column `expr` names, if it is one.
    pub(super) fn of(expr: &'a Expr) -> Option<Self> {
        match expr {
            Expr::Identifier(i) => Some(Self::bare(&i.value)),
            Expr::CompoundIdentifier(parts) => {
                Self::from_parts(parts.iter().map(|i| i.value.as_str()))
            }
            _ => None,
        }
    }

    pub(super) fn of_object(name: &'a ObjectName) -> Option<Self> {
        Self::from_parts(name.0.iter().map(ident_value))
    }

    /// Only the last two parts count: a database name before them is dropped.
    fn from_parts(parts: impl DoubleEndedIterator<Item = &'a str>) -> Option<Self> {
        let mut parts = parts.rev();
        let name = parts.next()?;

        Some(Self {
            qualifier: parts.next(),
            name,
        })
    }

    /// The place in `columns` of the column this reads. A bare name prefers a
    /// column without a qualifier, and a qualified one falls back to it, as the
    /// output of a `SELECT` has none. `"t.x"` in one pair of quotes means `t.x`
    /// only if no column has that name.
    pub(super) fn find(self, columns: &[Column]) -> Option<usize> {
        let named = |c: &Column| c.is_named(self.name);
        let unqualified = || columns.iter().position(|c| !c.is_qualified() && named(c));

        match self.qualifier {
            Some(q) => columns
                .iter()
                .position(|c| named(c) && c.is_from(q))
                .or_else(unqualified),
            None => unqualified()
                .or_else(|| columns.iter().position(named))
                .or_else(|| columns.iter().position(|c| c.is_path(self.name))),
        }
    }
}

impl fmt::Display for ColumnRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(qualifier) = self.qualifier {
            write!(f, "{qualifier}.")?;
        }

        f.write_str(self.name)
    }
}
