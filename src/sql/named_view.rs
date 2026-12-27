//! Views with explicit column names, `CREATE VIEW v (a, b) AS ...`. They must go on
//! returning as many columns as they name when a table gains some.

use super::analysis::ident_value;
use super::engine::SqlEngine;
use crate::MqdbError;
use crate::store::Catalog;
use sqlparser::ast::{
    ExcludeSelectItem, Ident, ObjectName, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, Statement, TableFactor, VisitMut, VisitorMut,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

const PREFIX: &str = "WITH __view";

/// The stored text of a view with column names: a wrapping CTE carries them.
pub(super) fn definition<'n>(names: impl Iterator<Item = &'n str>, query: &Query) -> String {
    let names: Vec<String> = names
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect();

    format!(
        "{PREFIX}({}) AS ({query}) SELECT * FROM __view",
        names.join(", ")
    )
}

struct HideAdded<'a> {
    table: &'a str,
    added: &'a [String],
}

impl HideAdded<'_> {
    fn qualifiers(&self, select: &Select) -> Vec<Ident> {
        select
            .from
            .iter()
            .flat_map(|from| {
                std::iter::once(&from.relation).chain(from.joins.iter().map(|j| &j.relation))
            })
            .filter_map(|factor| match factor {
                TableFactor::Table { name, alias, .. }
                    if name.0.len() == 1
                        && ident_value(&name.0[0]).to_lowercase() == self.table =>
                {
                    Some(match alias {
                        Some(alias) => alias.name.clone(),
                        None => Ident::with_quote('"', self.table),
                    })
                }
                _ => None,
            })
            .collect()
    }
}

impl VisitorMut for HideAdded<'_> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        let qualifiers = self.qualifiers(select);

        for item in &mut select.projection {
            let (shown, options) = match item {
                SelectItem::Wildcard(options) => (qualifiers.clone(), options),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => {
                    let of = name.0.last().map(ident_value).unwrap_or("").to_lowercase();
                    let mut shown = qualifiers.clone();
                    shown.retain(|q| q.value.to_lowercase() == of);
                    (shown, options)
                }
                _ => continue,
            };
            let hidden: Vec<ObjectName> = shown
                .iter()
                .flat_map(|q| {
                    self.added
                        .iter()
                        .map(|c| vec![q.clone(), Ident::with_quote('"', c)].into())
                })
                .collect();

            if hidden.is_empty() {
                continue;
            }

            let mut names = match options.opt_exclude.take() {
                Some(ExcludeSelectItem::Single(name)) => vec![name],
                Some(ExcludeSelectItem::Multiple(names)) => names,
                None => Vec::new(),
            };
            names.extend(hidden);
            options.opt_exclude = Some(ExcludeSelectItem::Multiple(names));
        }

        ControlFlow::Continue(())
    }
}

fn without_added(sql: &str, table: &str, added: &[String]) -> Option<String> {
    let mut statements = Parser::parse_sql(&GenericDialect {}, sql).ok()?;
    let [Statement::Query(query)] = statements.as_mut_slice() else {
        return None;
    };
    let _ = query.visit(&mut HideAdded { table, added });
    let sql = query.to_string();

    (sql.len() <= usize::from(u16::MAX)).then_some(sql)
}

fn dependents(catalog: &Catalog, table: &str) -> Vec<String> {
    let texts: Vec<(&String, String)> = catalog
        .views
        .iter()
        .map(|(name, sql)| (name, sql.to_lowercase()))
        .collect();
    let mut reached = HashSet::new();
    let mut pending = vec![table];

    while let Some(name) = pending.pop() {
        let name = name.replace('"', "\"\"");

        for (view, text) in &texts {
            if text.contains(&name) && reached.insert(view.as_str()) {
                pending.push(view);
            }
        }
    }

    let mut named: Vec<String> = reached
        .into_iter()
        .filter(|view| catalog.views[*view].starts_with(PREFIX))
        .map(str::to_owned)
        .collect();
    named.sort_unstable();
    named
}

impl SqlEngine<'_> {
    fn try_view(&self, catalog: &Arc<Catalog>, name: &str, sql: &str) -> Result<(), MqdbError> {
        let pinned = self.pinned.replace(Some(Arc::clone(catalog)));
        let result = self.exec_view_query(name, sql);
        *self.pinned.borrow_mut() = pinned;
        result.map(|_| ())
    }

    /// Keeps views with column names working in `next`, where `table` has gained the
    /// columns `added`. Fails if one that works now cannot be kept so.
    pub(super) fn keep_named_views(
        &self,
        next: &mut Catalog,
        table: &str,
        added: &[String],
    ) -> Result<(), MqdbError> {
        for name in dependents(next, table) {
            let sql = next.views[&name].clone();
            let after = Arc::new(next.clone());
            let Err(broken) = self.try_view(&after, &name, &sql) else {
                continue;
            };

            if let Some(kept) = without_added(&sql, table, added)
                && self.try_view(&after, &name, &kept).is_ok()
            {
                next.views.insert(name, kept);
            } else if self.try_view(&self.catalog(), &name, &sql).is_ok() {
                return Err(MqdbError::SqlExec(format!(
                    "cannot add columns to {table}, as view '{name}' would no longer work: \
                     {broken}; drop the view first"
                )));
            }
        }

        Ok(())
    }
}
