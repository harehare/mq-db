//! Equalities between columns, as far as they let a filter move between tables.

use sqlparser::ast::{BinaryOperator, Expr};

/// A column of the joined row, with the expression that names it.
#[derive(Clone)]
pub(super) struct Operand {
    pub(super) at: usize,
    pub(super) expr: Expr,
}

/// A conjunct of the `ON` of the join that adds `table`.
pub(super) struct OnConjunct {
    pub(super) table: usize,
    pub(super) inner: bool,
    pub(super) expr: Expr,
}

pub(super) struct Equalities {
    /// Columns a constant is known for.
    known: Vec<(usize, Expr)>,
    /// Hold on every result row, usable both ways.
    both: Vec<(Operand, Operand)>,
    /// `LEFT JOIN` equalities, kept side by side: (preserved, optional).
    outer: Vec<(Operand, Operand)>,
}

fn equality(expr: &Expr) -> Option<(&Expr, &Expr)> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => Some((left, right)),
        _ => None,
    }
}

fn int_literal(expr: &Expr) -> Option<Expr> {
    match expr {
        Expr::Value(v) if matches!(&v.value, sqlparser::ast::Value::Number(n, _) if n.parse::<i64>().is_ok()) => {
            Some(expr.clone())
        }
        _ => None,
    }
}

fn equals(column: &Expr, value: &Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(column.clone()),
        op: BinaryOperator::Eq,
        right: Box::new(value.clone()),
    }
}

impl Equalities {
    /// `int_column` gives the operand only for an integer column, where equality
    /// is transitive; `owner_of` gives the table a column belongs to.
    pub(super) fn new(
        where_conjuncts: &[Expr],
        on_conjuncts: &[OnConjunct],
        int_column: impl Fn(&Expr) -> Option<Operand>,
        owner_of: impl Fn(usize) -> Option<usize>,
    ) -> Self {
        let mut found = Self {
            known: Vec::new(),
            both: Vec::new(),
            outer: Vec::new(),
        };

        for (left, right) in where_conjuncts.iter().filter_map(equality) {
            match (int_column(left), int_column(right)) {
                (Some(l), Some(r)) => found.both.push((l, r)),
                (Some(c), None) => found
                    .known
                    .extend(int_literal(right).map(|value| (c.at, value))),
                (None, Some(c)) => found
                    .known
                    .extend(int_literal(left).map(|value| (c.at, value))),
                (None, None) => {}
            }
        }

        for on in on_conjuncts {
            let Some((left, right)) = equality(&on.expr) else {
                continue;
            };
            let (Some(l), Some(r)) = (int_column(left), int_column(right)) else {
                continue;
            };

            if on.inner {
                found.both.push((l, r));
                continue;
            }

            // Only matched pairs satisfy a `LEFT JOIN` equality.
            match (owner_of(l.at), owner_of(r.at)) {
                (Some(lo), Some(ro)) if ro == on.table && lo < on.table => found.outer.push((l, r)),
                (Some(lo), Some(ro)) if lo == on.table && ro < on.table => found.outer.push((r, l)),
                _ => {}
            }
        }

        found
    }

    pub(super) fn is_known(&self, column: usize) -> bool {
        self.known.iter().any(|(c, _)| *c == column)
    }

    fn value_of(&self, column: usize) -> Option<&Expr> {
        self.known
            .iter()
            .find(|(c, _)| *c == column)
            .map(|(_, value)| value)
    }

    /// The filters that follow from the constants of the `WHERE`, which every
    /// result row satisfies, each with the column it reads.
    pub(super) fn propagate_constants(&mut self) -> Vec<(usize, Expr)> {
        // A value known for an optional column holds for its partner too: the
        // row matched, or the `WHERE` would drop it.
        let edges: Vec<(&Operand, &Operand)> = self
            .both
            .iter()
            .flat_map(|(a, b)| [(a, b), (b, a)])
            .chain(self.outer.iter().map(|(p, o)| (o, p)))
            .collect();
        let mut derived = Vec::new();

        for _ in 0..=edges.len() {
            let mut changed = false;

            for (from, to) in &edges {
                let Some(value) = self.known.iter().find(|(c, _)| *c == from.at) else {
                    continue;
                };
                let value = value.1.clone();

                if self.known.iter().any(|(c, _)| *c == to.at) {
                    continue;
                }

                derived.push((to.at, equals(&to.expr, &value)));
                self.known.push((to.at, value));
                changed = true;
            }

            if !changed {
                break;
            }
        }

        // The other way only filters the optional table: its rows can match
        // just the preserved rows that survive, but the value is not a fact
        // about the output rows.
        for (preserved, optional) in &self.outer {
            if let Some(value) = self.value_of(preserved.at)
                && !self.is_known(optional.at)
            {
                derived.push((optional.at, equals(&optional.expr, value)));
            }
        }

        derived
    }

    /// The columns that must equal `column` in every row that uses it.
    pub(super) fn equal_to(&self, column: usize) -> Vec<&Operand> {
        let mut equal = vec![column];
        let mut targets = Vec::new();
        let mut next = 0;

        while let Some(&at) = equal.get(next) {
            // Not the outer edges: a row whose optional document did not match stays.
            for (l, r) in &self.both {
                for (from, to) in [(l, r), (r, l)] {
                    if from.at == at && !equal.contains(&to.at) {
                        equal.push(to.at);
                        targets.push(to);
                    }
                }
            }
            next += 1;
        }

        for (from, to) in &self.outer {
            if equal.contains(&from.at) && !equal.contains(&to.at) {
                targets.push(to);
            }
        }

        targets
    }
}
