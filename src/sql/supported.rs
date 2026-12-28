//! Rejects SQL the engine would otherwise accept and silently ignore.

use super::aggregate::has_aggregate;
use super::aggregate::is_aggregate_name;
use super::aggregate::percentile_fraction;
use super::aggregate_kind::AggKind;
use super::analysis::expr_has_subquery;
use super::datetime::IntervalSpan;
use super::expand::is_expansion;
use super::function::function_name;
use super::scalar::{arity, scalar_function};
use super::user_function::{CalledFunction, Functions};
use super::window::is_window_only_name;
use crate::MqdbError;
use sqlparser::ast::helpers::stmt_create_table::CreateTableBuilder;
use sqlparser::ast::{
    AlterTable, AlterTableOperation, BinaryOperator, ColumnOption, CreateTable, CreateView, Delete,
    Distinct, DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, GroupByExpr, InTarget, Insert, JoinOperator,
    LimitClause, OnConflictAction, OnInsert, OrderByKind, Query, Select, SelectFlavor, SelectItem,
    SetExpr, SetQuantifier, SqliteOnConflict, Statement, TableConstraint, TableFactor,
    TransactionMode, UnaryOperator, Update, Visit, Visitor, WildcardAdditionalOptions,
    visit_expressions,
};
use std::ops::ControlFlow;

/// Fails on any clause, operator or function of `stmt` that execution does not implement.
///
/// Returns the calls it makes to `functions`. A view, default or other schema
/// may call none, so that opening a database never runs the application's code.
pub(super) fn check(
    stmt: &Statement,
    functions: &Functions,
) -> Result<Vec<CalledFunction>, MqdbError> {
    let may_call = matches!(
        stmt,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Explain { .. }
    );
    let mut checker = Checker {
        functions: may_call.then_some(functions),
        ..Default::default()
    };

    match stmt.visit(&mut checker) {
        ControlFlow::Continue(()) => Ok(checker.called),
        ControlFlow::Break(what) => Err(MqdbError::SqlExec(format!("unsupported: {what}"))),
    }
}

#[derive(Default)]
struct Checker<'f> {
    functions: Option<&'f Functions>,
    /// Calls the statement makes to `functions`.
    called: Vec<CalledFunction>,
    /// `INTERVAL`s met as an operand of `+` or `-`, the only place they work.
    operands: Vec<*const Expr>,
}

type Check = ControlFlow<String>;

fn reject(present: bool, what: &str) -> Check {
    if present {
        ControlFlow::Break(what.to_string())
    } else {
        ControlFlow::Continue(())
    }
}

impl Visitor for Checker<'_> {
    type Break = String;

    fn pre_visit_statement(&mut self, stmt: &Statement) -> Check {
        match stmt {
            Statement::CreateTable(c) => create_table(c),
            Statement::AlterTable(a) => alter_table(a),
            Statement::CreateView(c) => create_view(c),
            Statement::Insert(i) => insert(i),
            Statement::Update(u) => update(u),
            Statement::Delete(d) => delete(d),
            Statement::Drop {
                cascade,
                restrict,
                purge,
                temporary,
                ..
            } => {
                reject(*cascade, "DROP ... CASCADE")?;
                reject(*restrict, "DROP ... RESTRICT")?;
                reject(*purge, "DROP ... PURGE")?;
                reject(*temporary, "DROP TEMPORARY")
            }
            Statement::StartTransaction {
                modes, statements, ..
            } => {
                let access = |m: &&TransactionMode| matches!(m, TransactionMode::AccessMode(_));
                reject(
                    modes.iter().filter(access).count() > 1,
                    "more than one access mode",
                )?;
                reject(!statements.is_empty(), "BEGIN ... END blocks")
            }
            Statement::Commit { chain, .. } => reject(*chain, "COMMIT AND CHAIN"),
            Statement::Rollback { chain, .. } => reject(*chain, "ROLLBACK AND CHAIN"),
            Statement::Explain {
                verbose,
                query_plan,
                estimate,
                format,
                options,
                ..
            } => reject(
                *verbose || *query_plan || *estimate || format.is_some() || options.is_some(),
                "EXPLAIN options",
            ),
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> Check {
        reject(query.fetch.is_some(), "FETCH (use LIMIT)")?;
        reject(!query.locks.is_empty(), "FOR UPDATE / FOR SHARE")?;
        reject(query.for_clause.is_some(), "FOR XML / FOR JSON")?;
        reject(query.settings.is_some(), "SETTINGS")?;
        reject(query.format_clause.is_some(), "FORMAT")?;
        reject(!query.pipe_operators.is_empty(), "pipe operators")?;

        if let Some(with) = &query.with {
            reject(with.cte_tables.iter().any(|c| c.from.is_some()), "CTE FROM")?;
        }

        if let Some(LimitClause::LimitOffset { limit_by, .. }) = &query.limit_clause {
            reject(!limit_by.is_empty(), "LIMIT ... BY")?;
        }

        if let Some(order_by) = &query.order_by {
            reject(order_by.interpolate.is_some(), "INTERPOLATE")?;
            match &order_by.kind {
                OrderByKind::All(_) => reject(true, "ORDER BY ALL")?,
                OrderByKind::Expressions(exprs) => {
                    reject(exprs.iter().any(|e| e.with_fill.is_some()), "WITH FILL")?;
                }
            }
        }

        set_expr(&query.body)
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> Check {
        match factor {
            TableFactor::Table {
                with_hints,
                version,
                partitions,
                json_path,
                sample,
                index_directives,
                inheritance,
                with_ordinality,
                ..
            } => {
                reject(!with_hints.is_empty(), "table hints")?;
                reject(version.is_some(), "table versions (AS OF)")?;
                reject(!partitions.is_empty(), "PARTITION")?;
                reject(json_path.is_some(), "table JSON paths")?;
                reject(sample.is_some(), "TABLESAMPLE")?;
                reject(!index_directives.is_empty(), "index hints")?;
                reject(inheritance.is_some(), "ONLY / inheritance")?;
                reject(*with_ordinality, "WITH ORDINALITY on a table")
            }
            TableFactor::Derived {
                lateral, sample, ..
            } => {
                reject(*lateral, "LATERAL")?;
                reject(sample.is_some(), "TABLESAMPLE")
            }
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> Check {
        match expr {
            Expr::Value(_)
            | Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Nested(_)
            | Expr::IsTrue(_)
            | Expr::IsNotTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotFalse(_)
            | Expr::IsUnknown(_)
            | Expr::IsNotUnknown(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsDistinctFrom(..)
            | Expr::IsNotDistinctFrom(..)
            | Expr::Trim { .. }
            | Expr::Substring { .. }
            | Expr::Position { .. }
            | Expr::SimilarTo { .. }
            | Expr::Overlay { .. }
            | Expr::Ceil { .. }
            | Expr::Floor { .. }
            | Expr::Extract { .. }
            | Expr::In {
                target: InTarget::List(_) | InTarget::Subquery(_),
                ..
            }
            | Expr::Between { .. }
            | Expr::Case { .. }
            | Expr::Subquery(_)
            | Expr::Exists { .. } => ControlFlow::Continue(()),
            Expr::Like { any, .. } | Expr::ILike { any, .. } => reject(*any, "LIKE ANY"),
            Expr::RLike { .. } => ControlFlow::Continue(()),
            Expr::Cast { format, .. } => reject(format.is_some(), "CAST ... FORMAT"),
            Expr::UnaryOp { op, .. } => reject(
                !matches!(
                    op,
                    UnaryOperator::Not
                        | UnaryOperator::Minus
                        | UnaryOperator::Plus
                        | UnaryOperator::BitwiseNot
                ),
                &format!("operator {op}"),
            ),
            Expr::BinaryOp { left, op, right } => {
                self.note_interval_operand(left, op, right);
                bit_operands(left, op, right)?;
                reject(!supported_binary(op), &format!("operator {op}"))
            }
            Expr::Interval(i) => {
                reject(
                    !self.operands.contains(&std::ptr::from_ref(expr)),
                    "INTERVAL other than added to or subtracted from a date",
                )?;
                reject(
                    IntervalSpan::parse(i).is_none(),
                    &format!("{expr} (use years to seconds in whole numbers)"),
                )
            }
            Expr::Function(f) => {
                if self.user_function(f)? {
                    ControlFlow::Continue(())
                } else {
                    function(f)
                }
            }
            other => reject(true, &format!("expression {other}")),
        }
    }
}

impl Checker<'_> {
    /// Checks a call of a registered function; `false` if `f` calls none.
    fn user_function(&mut self, f: &Function) -> ControlFlow<String, bool> {
        let name = function_name(f).to_ascii_lowercase();
        let Some(user) = self.functions.and_then(|all| all.get(&name)) else {
            return ControlFlow::Continue(false);
        };
        let plain = f.name.0.len() == 1
            && f.over.is_none()
            && f.filter.is_none()
            && f.within_group.is_empty()
            && f.null_treatment.is_none()
            && matches!(f.parameters, FunctionArguments::None);
        let args = match &f.args {
            FunctionArguments::List(l)
                if l.duplicate_treatment.is_none() && l.clauses.is_empty() =>
            {
                l.args
                    .iter()
                    .all(|a| matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))))
                    .then_some(l.args.len())
            }
            _ => None,
        };
        reject(
            !plain || args != Some(user.args),
            &format!(
                "this call of {name}(), which takes {} argument(s)",
                user.args
            ),
        )?;
        self.called.push(CalledFunction {
            name,
            args: user.args,
        });
        ControlFlow::Continue(true)
    }

    fn note_interval_operand(&mut self, left: &Expr, op: &BinaryOperator, right: &Expr) {
        let operands = match op {
            // Two intervals added together have no date to move.
            BinaryOperator::Plus if is_interval(left) && is_interval(right) => return,
            BinaryOperator::Plus => [Some(left), Some(right)],
            BinaryOperator::Minus => [None, Some(right)],
            _ => return,
        };

        for mut e in operands.into_iter().flatten() {
            while let Expr::Nested(inner) = e {
                e = inner;
            }

            if matches!(e, Expr::Interval(_)) {
                self.operands.push(std::ptr::from_ref(e));
            }
        }
    }
}

fn is_interval(mut e: &Expr) -> bool {
    while let Expr::Nested(inner) = e {
        e = inner;
    }

    matches!(e, Expr::Interval(_))
}

/// SQL dialects disagree on how `&`, `|` and shifts bind to each other, so
/// mixing them requires parentheses.
fn bit_operands(left: &Expr, op: &BinaryOperator, right: &Expr) -> Check {
    use BinaryOperator as Op;

    let class = |op: &Op| match op {
        Op::BitwiseAnd => Some(0),
        Op::BitwiseOr => Some(1),
        Op::PGBitwiseShiftLeft | Op::PGBitwiseShiftRight => Some(2),
        _ => None,
    };
    let mixed = |e: &Expr| {
        matches!(e, Expr::BinaryOp { op: inner, .. }
            if class(inner).is_some() && class(inner) != class(op))
    };
    reject(
        class(op).is_some() && (mixed(left) || mixed(right)),
        "mixing &, | and shifts without parentheses",
    )
}

fn supported_binary(op: &BinaryOperator) -> bool {
    use BinaryOperator as Op;

    matches!(
        op,
        Op::And
            | Op::Or
            | Op::Eq
            | Op::NotEq
            | Op::Lt
            | Op::LtEq
            | Op::Gt
            | Op::GtEq
            | Op::Plus
            | Op::Minus
            | Op::Multiply
            | Op::Divide
            | Op::Modulo
            | Op::Arrow
            | Op::LongArrow
            | Op::StringConcat
            | Op::PGRegexMatch
            | Op::PGRegexIMatch
            | Op::PGRegexNotMatch
            | Op::PGRegexNotIMatch
            | Op::BitwiseAnd
            | Op::BitwiseOr
            | Op::PGBitwiseShiftLeft
            | Op::PGBitwiseShiftRight
    )
}

/// The only spelling is `percentile_cont(<0..1>)` or `percentile_disc(<0..1>)`, then `WITHIN GROUP (ORDER BY x)`.
fn percentile(f: &Function) -> Check {
    let name = function_name(f).to_ascii_lowercase();
    let plain = matches!(&f.args, FunctionArguments::List(l) if l.duplicate_treatment.is_none());
    let placeholder = matches!(&f.args, FunctionArguments::List(l) if matches!(
        l.args.as_slice(),
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))]
            if matches!(v.value, sqlparser::ast::Value::Placeholder(_))
    ));
    reject(
        !plain || (!placeholder && percentile_fraction(f).is_none()),
        &format!("{name}() without one constant fraction between 0 and 1"),
    )?;
    reject(
        !matches!(f.within_group.as_slice(), [key]
            if key.with_fill.is_none() && !expr_has_subquery(&key.expr)),
        &format!("{name}() without WITHIN GROUP (ORDER BY <one expression>)"),
    )
}

fn function(f: &Function) -> Check {
    let name = function_name(f).to_ascii_lowercase();
    let what = |clause: &str| format!("{clause} in {name}()");

    reject(f.name.0.len() > 1, &format!("function {}", f.name))?;
    if f.over.is_some() {
        reject(
            !is_window_only_name(&name)
                && !AggKind::from_name(&name).is_some_and(AggKind::takes_window),
            &format!("window function {name}()"),
        )?;
    } else {
        reject(
            is_window_only_name(&name),
            &format!("{name}() without OVER"),
        )?;
        reject(
            !is_aggregate_name(&name) && scalar_function(&name).is_none(),
            &format!("function {name}()"),
        )?;
        let given = match &f.args {
            FunctionArguments::List(list) => list.args.len(),
            _ => 0,
        };
        let (least, most) = arity(&name);
        reject(
            !is_aggregate_name(&name) && !(least..=most).contains(&given),
            &format!("{given} argument(s) to {name}()"),
        )?;
    }

    if let Some(filter) = &f.filter {
        reject(!is_aggregate_name(&name), &what("FILTER"))?;
        reject(expr_has_subquery(filter), &what("a subquery in FILTER"))?;
    }
    let kind = AggKind::from_name(&name);

    if kind == Some(AggKind::Object) {
        let two = matches!(&f.args, FunctionArguments::List(l) if l.args.len() == 2);
        reject(!two, &format!("{name}() without a key and a value"))?;
    }
    if matches!(kind, Some(AggKind::Extreme { .. })) {
        let two = matches!(&f.args, FunctionArguments::List(l)
            if l.args.len() == 2 && l.duplicate_treatment != Some(DuplicateTreatment::Distinct));
        reject(
            !two,
            &format!("{name}() without a value and a key, or with DISTINCT"),
        )?;
    }
    if matches!(kind, Some(AggKind::Percentile { .. })) {
        percentile(f)?;
    } else {
        reject(!f.within_group.is_empty(), &what("WITHIN GROUP"))?;
    }
    reject(f.null_treatment.is_some(), &what("IGNORE / RESPECT NULLS"))?;
    reject(
        !matches!(f.parameters, FunctionArguments::None),
        &what("parameters"),
    )?;

    let FunctionArguments::List(list) = &f.args else {
        return ControlFlow::Continue(());
    };

    reject(
        kind.is_some_and(AggKind::takes_one_argument) && list.args.len() > 1,
        &what("more than one argument"),
    )?;
    let ordered = kind.is_some_and(AggKind::takes_order_by);
    reject(
        !list.clauses.iter().all(|c| {
            ordered && f.over.is_none() && matches!(c, FunctionArgumentClause::OrderBy(_))
        }),
        &what("ORDER BY / LIMIT"),
    )?;
    reject(
        list.duplicate_treatment == Some(DuplicateTreatment::Distinct)
            && !(f.over.is_none() && is_aggregate_name(&name)),
        &what("DISTINCT"),
    )?;
    reject(
        list.args.iter().any(|a| match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(_)) => false,
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => name != "count",
            _ => true,
        }),
        &what("this argument form"),
    )
}

fn set_expr(body: &SetExpr) -> Check {
    match body {
        SetExpr::Select(s) => select(s),
        SetExpr::SetOperation {
            left,
            set_quantifier,
            right,
            ..
        } => {
            reject(
                matches!(
                    set_quantifier,
                    SetQuantifier::ByName
                        | SetQuantifier::AllByName
                        | SetQuantifier::DistinctByName
                ),
                "BY NAME",
            )?;
            set_expr(left)?;
            set_expr(right)
        }
        _ => ControlFlow::Continue(()),
    }
}

fn select(s: &Select) -> Check {
    if matches!(s.distinct, Some(Distinct::On(_))) {
        let grouped = !matches!(&s.group_by, GroupByExpr::Expressions(e, _) if e.is_empty());
        reject(
            grouped || has_aggregate(&s.projection),
            "DISTINCT ON with aggregates",
        )?;
    }
    reject(s.select_modifiers.is_some(), "SELECT modifiers")?;
    reject(s.top.is_some(), "TOP (use LIMIT)")?;
    reject(s.exclude.is_some(), "EXCLUDE")?;
    reject(s.into.is_some(), "SELECT INTO")?;
    reject(!s.lateral_views.is_empty(), "LATERAL VIEW")?;
    reject(s.prewhere.is_some(), "PREWHERE")?;
    reject(!s.connect_by.is_empty(), "CONNECT BY")?;
    reject(!s.cluster_by.is_empty(), "CLUSTER BY")?;
    reject(!s.distribute_by.is_empty(), "DISTRIBUTE BY")?;
    reject(!s.sort_by.is_empty(), "SORT BY")?;
    reject(s.value_table_mode.is_some(), "SELECT AS VALUE / STRUCT")?;
    reject(
        s.flavor == SelectFlavor::FromFirstNoSelect,
        "FROM without SELECT",
    )?;

    match &s.group_by {
        GroupByExpr::All(modifiers) | GroupByExpr::Expressions(_, modifiers) => {
            reject(!modifiers.is_empty(), "GROUP BY modifiers")?;
        }
    }

    for item in &s.projection {
        match item {
            SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => {
                wildcard(options)?;
            }
            SelectItem::ExprWithAliases { .. } => reject(true, "multiple column aliases")?,
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => {}
        }
    }

    for twj in &s.from {
        for join in &twj.joins {
            reject(join.global, "GLOBAL JOIN")?;
            let unnest = is_expansion(&join.relation);
            match &join.join_operator {
                JoinOperator::Join(_)
                | JoinOperator::Inner(_)
                | JoinOperator::Left(_)
                | JoinOperator::LeftOuter(_)
                | JoinOperator::CrossJoin(_) => {}
                JoinOperator::Right(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_) => {
                    reject(unnest, "RIGHT / FULL JOIN with UNNEST or json_each")?
                }
                JoinOperator::CrossApply | JoinOperator::OuterApply => reject(!unnest, "APPLY")?,
                _ => reject(true, "this join type")?,
            }
        }
    }

    ControlFlow::Continue(())
}

fn wildcard(o: &WildcardAdditionalOptions) -> Check {
    reject(
        o.opt_ilike.is_some()
            || o.opt_except.is_some()
            || o.opt_replace.is_some()
            || o.opt_rename.is_some(),
        "options after *",
    )
}

fn create_table(c: &CreateTable) -> Check {
    let supported = CreateTableBuilder::new(c.name.clone())
        .or_replace(c.or_replace)
        .if_not_exists(c.if_not_exists)
        .columns(c.columns.clone())
        .constraints(c.constraints.clone())
        .query(c.query.clone())
        .build();
    reject(*c != supported, "CREATE TABLE option")?;

    for column in &c.columns {
        for option in &column.options {
            reject(
                !matches!(
                    option.option,
                    ColumnOption::Null
                        | ColumnOption::NotNull
                        | ColumnOption::Default(_)
                        | ColumnOption::Unique(_)
                        | ColumnOption::PrimaryKey(_)
                ),
                &format!("column option {}", option.option),
            )?;
        }
    }

    for constraint in &c.constraints {
        reject(
            !matches!(
                constraint,
                TableConstraint::Unique(_) | TableConstraint::PrimaryKey(_)
            ),
            &format!("constraint {constraint}"),
        )?;
    }

    ControlFlow::Continue(())
}

fn alter_table(a: &AlterTable) -> Check {
    let AlterTable {
        only,
        operations,
        location,
        on_cluster,
        table_type,
        ..
    } = a;
    reject(
        *only || location.is_some() || on_cluster.is_some() || table_type.is_some(),
        "ALTER TABLE option",
    )?;

    for operation in operations {
        let alone = operations.len() == 1;

        match operation {
            AlterTableOperation::DropColumn { drop_behavior, .. } => {
                reject(!alone, "DROP COLUMN with other changes")?;
                reject(
                    drop_behavior.is_some(),
                    "DROP COLUMN ... CASCADE / RESTRICT",
                )?;
                continue;
            }
            AlterTableOperation::RenameColumn { .. } => {
                reject(!alone, "RENAME COLUMN with other changes")?;
                continue;
            }
            _ => {}
        }

        let AlterTableOperation::AddColumn {
            column_def,
            column_position: None,
            ..
        } = operation
        else {
            return reject(true, &format!("ALTER TABLE ... {operation}"));
        };

        for option in &column_def.options {
            reject(
                !matches!(
                    option.option,
                    ColumnOption::Null | ColumnOption::NotNull | ColumnOption::Default(_)
                ),
                &format!("ADD COLUMN with {}", option.option),
            )?;
        }
    }

    ControlFlow::Continue(())
}

fn create_view(c: &CreateView) -> Check {
    reject(c.materialized, "MATERIALIZED VIEW")?;
    reject(c.temporary, "TEMPORARY VIEW")?;
    reject(c.secure || c.or_alter, "CREATE VIEW option")?;
    reject(c.to.is_some() || c.params.is_some(), "CREATE VIEW option")?;
    reject(!c.cluster_by.is_empty(), "CLUSTER BY")
}

fn insert(i: &Insert) -> Check {
    reject(
        !matches!(
            i.or,
            None | Some(SqliteOnConflict::Ignore | SqliteOnConflict::Replace)
        ),
        "INSERT OR ROLLBACK / ABORT / FAIL",
    )?;
    reject(
        matches!(i.on, Some(OnInsert::DuplicateKeyUpdate(_))),
        "ON DUPLICATE KEY UPDATE (use ON CONFLICT)",
    )?;
    let clauses = [i.or.is_some(), i.replace_into, i.ignore, i.on.is_some()];
    reject(
        clauses.iter().filter(|c| **c).count() > 1,
        "more than one conflict clause",
    )?;

    if let Some(OnInsert::OnConflict(on)) = &i.on
        && let OnConflictAction::DoUpdate(update) = &on.action
    {
        for a in &update.assignments {
            row_expr(&a.value, "DO UPDATE")?;
        }

        if let Some(e) = &update.selection {
            row_expr(e, "DO UPDATE")?;
        }
    }

    returning_list(i.returning.as_deref())?;
    reject(i.output.is_some(), "OUTPUT")?;
    reject(i.overwrite, "INSERT OVERWRITE")?;
    reject(i.by_name, "BY NAME")?;
    reject(i.partitioned.is_some(), "PARTITION")?;
    reject(i.overriding.is_some(), "OVERRIDING")?;
    reject(!i.assignments.is_empty(), "INSERT ... SET")?;
    reject(i.insert_alias.is_some(), "INSERT aliases")
}

/// An expression over one row of the target table: no subquery or aggregate.
fn row_expr(e: &Expr, clause: &str) -> Check {
    reject(expr_has_subquery(e), &format!("a subquery in {clause}"))?;
    let aggregate = has_aggregate(&[SelectItem::UnnamedExpr(e.clone())]);
    reject(aggregate, &format!("an aggregate in {clause}"))?;
    let window = visit_expressions(e, |e| match e {
        Expr::Function(f) if f.over.is_some() => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    });
    reject(window.is_break(), &format!("a window function in {clause}"))
}

fn returning_list(items: Option<&[SelectItem]>) -> Check {
    for item in items.unwrap_or_default() {
        if let SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } = item {
            row_expr(e, "RETURNING")?;
        }
    }

    ControlFlow::Continue(())
}

fn update(u: &Update) -> Check {
    reject(u.or.is_some(), "UPDATE OR ...")?;
    returning_list(u.returning.as_deref())?;
    reject(u.output.is_some(), "OUTPUT")?;
    reject(!u.order_by.is_empty(), "UPDATE ... ORDER BY")?;
    reject(u.limit.is_some(), "UPDATE ... LIMIT")
}

fn delete(d: &Delete) -> Check {
    returning_list(d.returning.as_deref())?;
    reject(d.output.is_some(), "OUTPUT")?;
    reject(!d.order_by.is_empty(), "DELETE ... ORDER BY")?;
    reject(d.limit.is_some(), "DELETE ... LIMIT")
}
