//! Views with explicit column names, `CREATE VIEW v (a, b) AS ...`. They must go on
//! returning as many columns as they name when a table gains some.

use super::analysis::ident_value;
use super::engine::SqlEngine;
use super::query::recursive_union;
use crate::MqdbError;
use crate::store::Catalog;
use sqlparser::ast::{
    ExcludeSelectItem, Ident, ObjectName, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, Statement, TableFactor, Visit, VisitMut, Visitor, VisitorMut,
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

#[derive(Default)]
struct CteScope {
    ctes: Vec<String>,
    recursive: bool,
    bound: usize,
    own_name: Option<String>,
    finished_selects: usize,
}

#[derive(Default)]
struct CteScopes(Vec<CteScope>);

impl CteScopes {
    fn enter(&mut self, query: &Query) {
        let own_name = self
            .0
            .last()
            .filter(|parent| parent.recursive)
            .and_then(|parent| parent.ctes.get(parent.bound))
            .filter(|name| recursive_union(name, query).is_some())
            .cloned();
        let ctes = query.with.iter().flat_map(|w| &w.cte_tables);

        self.0.push(CteScope {
            ctes: ctes.map(|c| c.alias.name.value.to_lowercase()).collect(),
            recursive: query.with.as_ref().is_some_and(|w| w.recursive),
            own_name,
            ..CteScope::default()
        });
    }

    fn leave(&mut self) {
        self.0.pop();

        if let Some(parent) = self.0.last_mut() {
            parent.bound = (parent.bound + 1).min(parent.ctes.len());
        }
    }

    fn leave_select(&mut self) {
        if let Some(scope) = self.0.last_mut() {
            scope.finished_selects += 1;
        }
    }

    fn binds(&self, name: &str) -> bool {
        self.0.iter().any(|scope| {
            let in_recursive_term = scope.finished_selects == 1;

            scope.ctes[..scope.bound].iter().any(|cte| cte == name)
                || (in_recursive_term && scope.own_name.as_deref() == Some(name))
        })
    }

    fn catalog_name(&self, factor: &TableFactor) -> Option<String> {
        let TableFactor::Table {
            name, args: None, ..
        } = factor
        else {
            return None;
        };
        let [part] = name.0.as_slice() else {
            return None;
        };
        let name = ident_value(part).to_lowercase();

        (!self.binds(&name)).then_some(name)
    }
}

#[derive(Default)]
struct References {
    scopes: CteScopes,
    names: Vec<String>,
}

impl Visitor for References {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.scopes.enter(query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &Select) -> ControlFlow<()> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        self.names.extend(self.scopes.catalog_name(factor));
        ControlFlow::Continue(())
    }
}

fn references(sql: &str) -> Vec<String> {
    let mut found = References::default();

    if let Ok(statements) = Parser::parse_sql(&GenericDialect {}, sql) {
        let _ = statements.visit(&mut found);
    }

    found.names
}

struct HideAdded<'a> {
    scopes: CteScopes,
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
                TableFactor::Table { alias, .. }
                    if self.scopes.catalog_name(factor).as_deref() == Some(self.table) =>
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

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.scopes.enter(query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.scopes.leave();
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<()> {
        self.scopes.leave_select();
        ControlFlow::Continue(())
    }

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
    let _ = query.visit(&mut HideAdded {
        scopes: CteScopes::default(),
        table,
        added,
    });
    let sql = query.to_string();

    (sql.len() <= usize::from(u16::MAX)).then_some(sql)
}

fn push_after_inputs<'c>(
    view: &'c str,
    catalog: &'c Catalog,
    pending: &mut HashSet<&'c str>,
    ordered: &mut Vec<String>,
) {
    if !pending.remove(view) {
        return;
    }

    let sql = &catalog.views[view];

    for input in references(sql) {
        if let Some((input, _)) = catalog.views.get_key_value(&input) {
            push_after_inputs(input, catalog, pending, ordered);
        }
    }

    if sql.starts_with(PREFIX) {
        ordered.push(view.to_owned());
    }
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

    let mut views: Vec<&str> = reached.iter().copied().collect();
    views.sort_unstable();
    let mut ordered = Vec::new();

    for view in views {
        push_after_inputs(view, catalog, &mut reached, &mut ordered);
    }

    ordered
}

impl SqlEngine<'_> {
    fn try_view(&self, catalog: &Arc<Catalog>, name: &str, sql: &str) -> Result<(), MqdbError> {
        let pinned = self.pinned.replace(Some(Arc::clone(catalog)));
        let result = self.exec_view_query(name, sql, None);
        *self.pinned.borrow_mut() = pinned;
        result.map(|_| ())
    }

    /// Fails if a view works now but would not in `next`.
    pub(super) fn keep_working_views(&self, next: &Catalog) -> Result<(), MqdbError> {
        let after = Arc::new(next.clone());

        for (name, sql) in &next.views {
            if let Err(broken) = self.try_view(&after, name, sql)
                && self.try_view(&self.catalog(), name, sql).is_ok()
            {
                return Err(MqdbError::SqlExec(format!(
                    "view '{name}' would no longer work: {broken}; drop the view first"
                )));
            }
        }

        Ok(())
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
