//! A statement parsed once and analysed from its AST.

use super::aggregate::{agg_kind, percentile_fraction};
use super::aggregate_kind::AggKind;
use super::analysis::ident_value;
use super::copy::writes_files;
use super::desugar::desugar;
use super::output::QueryOutput;
use super::rows::{ColumnNeeds, ReferencedColumns};
use super::table_function::TableFunction;
use super::user_function::{CalledFunction, Functions};
use super::value::Value as Param;
use super::write_back::statement_writes_markdown;
use crate::MqdbError;
use sqlparser::ast::{
    Expr, JoinConstraint, JoinOperator, Query, SelectItem, SetExpr, Statement, TableFactor,
    TableWithJoins, UpdateTableFromKind, Value, Visit, VisitMut, Visitor, VisitorMut,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::ops::ControlFlow;
use std::sync::Arc;

/// A SQL statement ready to run with [`SqlEngine::execute_parsed`](super::SqlEngine::execute_parsed)
/// or [`DocumentStore::execute_parsed_mut`](crate::DocumentStore::execute_parsed_mut).
#[derive(Debug, Clone)]
pub struct ParsedStatement {
    pub(super) kind: Kind,
    /// Registered functions it calls, which whatever runs it must have.
    pub(super) user_functions: Vec<CalledFunction>,
    /// Rows it must change or return when run in a transaction.
    expected_rows: Option<usize>,
}

#[derive(Debug, Clone)]
pub(super) enum Kind {
    /// `DESC`, `SUMMARIZE`, `SHOW TABLES`, `SHOW INDEXES` and `DETACH`, which the parser
    /// does not read the way mq-db means them. Holds the trimmed text.
    Meta(String),
    Sql(Box<Statement>, StatementFacts),
}

#[derive(Debug, Clone)]
pub(super) struct StatementFacts {
    pub(super) needs: ColumnNeeds,
    pub(super) referenced: Option<ReferencedColumns>,
    pub(super) uses_bm25: bool,
    reads_only_documents: bool,
    touches_files: bool,
    /// A `percentile_cont()` whose fraction is unbound or outside 0 to 1.
    pub(super) bad_percentile: bool,
    /// Queries in the statement, nested ones included.
    queries: usize,
}

/// How much a statement can change; see [`ParsedStatement::class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementClass {
    /// Changes nothing.
    Read,
    /// Changes rows: `INSERT`, `UPDATE`, `DELETE`.
    Write,
    /// Changes tables, indexes or what the session can see, or is not recognised.
    Schema,
}

impl ParsedStatement {
    /// A fixed, low-cardinality name of the statement, for metrics.
    pub fn type_label(&self) -> &'static str {
        let Kind::Sql(stmt, _) = &self.kind else {
            return "show";
        };
        match stmt.as_ref() {
            Statement::Query(_) => "select",
            Statement::Insert(_) => "insert",
            Statement::Update(_) => "update",
            Statement::Delete(_) => "delete",
            Statement::CreateTable(_) | Statement::CreateIndex(_) | Statement::CreateView(_) => {
                "create"
            }
            Statement::AlterTable(_) => "alter",
            Statement::Drop { .. } => "drop",
            Statement::Explain { .. } => "explain",
            _ => "other",
        }
    }

    /// [`parse`](Self::parse), but refuses a second statement instead of
    /// ignoring it.
    pub fn parse_single(sql: &str) -> Result<Self, MqdbError> {
        let tokens = Tokenizer::new(&GenericDialect {}, sql)
            .tokenize()
            .map_err(|e| MqdbError::SqlParse(e.to_string()))?;
        if tokens
            .iter()
            .skip_while(|t| **t != Token::SemiColon)
            .any(|t| !matches!(t, Token::SemiColon | Token::Whitespace(_)))
        {
            return Err(MqdbError::SqlParse("expected a single statement".into()));
        }
        Self::parse(sql)
    }

    /// Parses the first statement of `sql`. To call registered functions, use
    /// [`SqlEngine::prepare`](super::SqlEngine::prepare).
    pub fn parse(sql: &str) -> Result<Self, MqdbError> {
        Self::parse_with(sql, &Functions::default())
    }

    pub(super) fn parse_with(sql: &str, functions: &Functions) -> Result<Self, MqdbError> {
        let trimmed = sql.trim().trim_end_matches(';').trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("DESC ")
            || upper.starts_with("DESCRIBE ")
            || upper.starts_with("SUMMARIZE ")
            || matches!(
                upper.as_str(),
                "SHOW TABLES" | "SHOW INDEXES" | "SHOW INDEX"
            )
            || upper.starts_with("DETACH")
        {
            if upper.starts_with("SUMMARIZE ") {
                // Surface a syntax error here, before any permission check.
                Self::parse(&super::summarize::summarize_query(&trimmed[10..]))?;
            }

            return Ok(Self {
                kind: Kind::Meta(trimmed.to_string()),
                expected_rows: None,
                user_functions: Vec::new(),
            });
        }
        super::nesting::check(sql)?;
        let mut stmt = Parser::parse_sql(&GenericDialect {}, sql)
            .map_err(|e| MqdbError::SqlParse(e.to_string()))?
            .into_iter()
            .next()
            .ok_or_else(|| MqdbError::SqlParse("empty query".into()))?;
        desugar(&mut stmt)?;
        let user_functions = super::supported::check(&stmt, functions)?;
        let facts = StatementFacts::of(&stmt);
        Ok(Self {
            kind: Kind::Sql(Box::new(stmt), facts),
            expected_rows: None,
            user_functions,
        })
    }

    /// Makes [`execute_transaction`](super::SqlEngine::execute_transaction) and
    /// [`SqlTransaction::execute_parsed`](crate::SqlTransaction::execute_parsed) fail with
    /// [`MqdbError::UnexpectedRows`] unless the statement changes (`INSERT`,
    /// `UPDATE`, `DELETE`) or returns (`SELECT`) exactly `n` rows. Other
    /// statements are refused. Running it outside a transaction does not check the
    /// count.
    ///
    /// For `blocks`, the count is of the blocks that the new Markdown parses to: a
    /// paragraph inserted with a blank line in its content is two. A change that also
    /// alters blocks it does not name, such as an unclosed code fence, is refused.
    pub fn expect_rows(mut self, n: usize) -> Result<Self, MqdbError> {
        let counts_rows = matches!(&self.kind, Kind::Sql(stmt, _) if matches!(
            **stmt,
            Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        ));

        if !counts_rows {
            return Err(MqdbError::SqlExec(
                "a row count can be expected only of SELECT, INSERT, UPDATE and DELETE".into(),
            ));
        }

        self.expected_rows = Some(n);
        Ok(self)
    }

    pub(crate) fn expects_rows(&self) -> bool {
        self.expected_rows.is_some()
    }

    /// Fails if `out`, its result, breaks [`expect_rows`](Self::expect_rows).
    pub(crate) fn check_expected_rows(&self, out: &QueryOutput) -> Result<(), MqdbError> {
        let (Some(expected), Kind::Sql(stmt, _)) = (self.expected_rows, &self.kind) else {
            return Ok(());
        };
        let reports_count = match &**stmt {
            Statement::Insert(i) => i.returning.is_none(),
            Statement::Update(u) => u.returning.is_none(),
            Statement::Delete(d) => d.returning.is_none(),
            _ => false,
        };
        let actual = match out.rows.first().and_then(|r| r.first()) {
            Some(super::value::Value::Int(n)) if reports_count => *n as usize,
            _ => out.rows.len(),
        };

        if actual == expected {
            Ok(())
        } else {
            Err(MqdbError::UnexpectedRows { expected, actual })
        }
    }

    /// Replaces each `$1`, `$2`, ... with the matching entry of `params`, as a
    /// typed value in the AST, never as SQL text. The count must match exactly.
    pub fn bind(self, params: &[serde_json::Value]) -> Result<Self, MqdbError> {
        let params = params
            .iter()
            .enumerate()
            .map(|(i, p)| json_param(i + 1, p))
            .collect::<Result<Vec<_>, _>>()?;
        self.bind_owned(&params)
    }

    /// [`bind`](Self::bind) on a copy, so one parsed statement runs many times.
    pub fn bind_values(&self, params: &[Param]) -> Result<Self, MqdbError> {
        self.clone().bind_owned(params)
    }

    fn bind_owned(mut self, params: &[Param]) -> Result<Self, MqdbError> {
        let Kind::Sql(stmt, facts) = &mut self.kind else {
            return if params.is_empty() {
                Ok(self)
            } else {
                Err(MqdbError::SqlParse(
                    "params are not supported for this statement".into(),
                ))
            };
        };
        let mut binder = Binder {
            params,
            used: vec![false; params.len()],
            error: None,
        };
        let _ = VisitMut::visit(&mut **stmt, &mut binder);

        if let Some(e) = binder.error {
            return Err(MqdbError::SqlParse(e));
        }

        if let Some(i) = binder.used.iter().position(|u| !u) {
            return Err(MqdbError::SqlParse(format!(
                "params has {} values but ${} is never used",
                params.len(),
                i + 1
            )));
        }

        *facts = StatementFacts::of(stmt);
        Ok(self)
    }

    /// Whether running this needs block data loaded. `false` only for a
    /// query that reads nothing but `documents`.
    pub fn needs_blocks(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => true,
            Kind::Sql(_, facts) => !facts.reads_only_documents,
        }
    }

    /// Whether this is `PRAGMA integrity_check`, which reads the store file
    /// rather than the loaded store.
    pub fn is_integrity_check(&self) -> bool {
        matches!(&self.kind, Kind::Sql(stmt, _) if matches!(
            &**stmt,
            Statement::Pragma { name, value: None, .. }
                if name.to_string().eq_ignore_ascii_case("integrity_check")
        ))
    }

    /// Anything that can change data, schema or the session (`DETACH`).
    pub fn modifies_data(&self) -> bool {
        self.class() != StatementClass::Read
    }

    /// Unrecognised statements are [`StatementClass::Schema`], so narrower keys
    /// refuse them until classified here.
    pub fn class(&self) -> StatementClass {
        if self.is_integrity_check() {
            return StatementClass::Read;
        }

        match &self.kind {
            Kind::Meta(text) => {
                if text
                    .get(..6)
                    .is_some_and(|h| h.eq_ignore_ascii_case("DETACH"))
                {
                    StatementClass::Schema
                } else {
                    StatementClass::Read
                }
            }
            Kind::Sql(stmt, _) => match **stmt {
                Statement::Query(_)
                | Statement::Explain { .. }
                | Statement::ExplainTable { .. }
                | Statement::ShowTables { .. }
                | Statement::ShowColumns { .. }
                | Statement::ShowVariable { .. } => StatementClass::Read,
                Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
                    StatementClass::Write
                }
                _ => StatementClass::Schema,
            },
        }
    }

    /// Whether this is `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT` or similar.
    pub fn is_transaction_control(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => false,
            Kind::Sql(stmt, _) => matches!(
                **stmt,
                Statement::StartTransaction { .. }
                    | Statement::Commit { .. }
                    | Statement::Rollback { .. }
                    | Statement::Savepoint { .. }
                    | Statement::ReleaseSavepoint { .. }
            ),
        }
    }

    /// Whether this may run in a transaction: it changes nothing but tables,
    /// views and vector indexes.
    pub fn can_roll_back(&self) -> bool {
        !self.is_transaction_control()
            && !self.needs_write_back()
            && !self.escapes_transaction()
            && !matches!(&self.kind, Kind::Sql(stmt, _) if matches!(**stmt, Statement::Pragma { .. }))
    }

    /// Whether this has an effect that `ROLLBACK` does not undo: `ATTACH`, `DETACH`
    /// and `COPY`. Changes to Markdown files wait for `COMMIT`, so they do not.
    pub(crate) fn escapes_transaction(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => self.class() == StatementClass::Schema,
            Kind::Sql(stmt, _) => matches!(
                **stmt,
                Statement::AttachDatabase { .. } | Statement::Copy { .. }
            ),
        }
    }

    /// Whether this is an `INSERT ... VALUES`, `UPDATE` or `DELETE` of table rows
    /// without a subquery, so that other changes can share its commit without
    /// waiting long for it.
    pub fn is_short_change(&self) -> bool {
        let Kind::Sql(stmt, facts) = &self.kind else {
            return false;
        };
        let short = match &**stmt {
            // The `VALUES` itself is a query.
            Statement::Insert(i) => {
                facts.queries <= 1
                    && i.source
                        .as_ref()
                        .is_some_and(|q| matches!(*q.body, SetExpr::Values(_)))
            }
            // Joining other tables may take long.
            Statement::Update(u) => facts.queries == 0 && u.from.is_none(),
            Statement::Delete(d) => facts.queries == 0 && d.using.is_none(),
            _ => false,
        };

        short && self.can_roll_back()
    }

    /// Whether the outcome depends on stored rows and so reveals data: a key
    /// without read access must be refused.
    pub fn reads_existing_data(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => false,
            Kind::Sql(stmt, facts) => match &**stmt {
                // A conflict clause or `RETURNING` reports on rows already there.
                Statement::Insert(i) => {
                    i.on.is_some()
                        || i.or.is_some()
                        || i.replace_into
                        || i.ignore
                        || i.returning.is_some()
                        // The `VALUES` itself is one; more read something.
                        || facts.queries > 1
                        || i.source
                            .as_ref()
                            .is_some_and(|q| !matches!(*q.body, SetExpr::Values(_)))
                }
                Statement::Update(_) | Statement::Delete(_) => true,
                _ => facts.queries > 0,
            },
        }
    }

    /// Whether this reads or writes files named in the SQL. Servers taking remote
    /// SQL should refuse these.
    pub fn touches_files(&self) -> bool {
        match &self.kind {
            Kind::Meta(text) => match text.get(..10) {
                Some(head) if head.eq_ignore_ascii_case("SUMMARIZE ") => {
                    Self::parse(&super::summarize::summarize_query(&text[10..]))
                        .map_or(true, |inner| inner.touches_files())
                }
                _ => false,
            },
            Kind::Sql(_, facts) => facts.touches_files,
        }
    }

    /// Whether running this would modify Markdown files: `UPDATE`/`DELETE`/
    /// `INSERT` on `blocks`.
    pub fn needs_write_back(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => false,
            Kind::Sql(stmt, _) => statement_writes_markdown(stmt),
        }
    }
}

impl StatementFacts {
    pub(super) fn of(stmt: &Statement) -> Self {
        let mut v = FactsVisitor::default();
        let _ = stmt.visit(&mut v);
        let is_query = matches!(stmt, Statement::Query(_));
        let is_plain_query = matches!(stmt, Statement::Query(q) if q.with.is_none());
        let named = is_query && !v.all_columns && !v.uses_bm25;
        Self {
            needs: if v.all_columns {
                // `*` leaves the hidden `section_path` out.
                ColumnNeeds {
                    section_path: v.needs.section_path,
                    ..ColumnNeeds::ALL
                }
            } else {
                v.needs
            },
            referenced: named.then(|| Arc::new(v.columns)),
            uses_bm25: v.uses_bm25,
            reads_only_documents: is_plain_query
                && !v.uses_bm25
                && v.relations.iter().all(|r| r == "documents"),
            bad_percentile: v.bad_percentile,
            queries: v.queries,
            touches_files: writes_files(stmt)
                || matches!(stmt, Statement::AttachDatabase { .. })
                || v.calls_file_reader,
        }
    }
}

struct Binder<'a> {
    params: &'a [Param],
    used: Vec<bool>,
    error: Option<String>,
}

fn json_param(index: usize, param: &serde_json::Value) -> Result<Param, MqdbError> {
    Ok(match param {
        serde_json::Value::Null => Param::Null,
        serde_json::Value::Bool(b) => Param::Bool(*b),
        // An integer past `i64` keeps the value a literal of its digits would have.
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Param::Int(i),
            (None, Some(f)) => Param::Float(f),
            (None, None) => Param::Null,
        },
        serde_json::Value::String(s) => Param::str(s.as_str()),
        _ => {
            return Err(MqdbError::SqlParse(format!(
                "${index} must be a string, number, boolean or null"
            )));
        }
    })
}

impl Binder<'_> {
    fn value(&mut self, token: &str) -> Result<Value, String> {
        let index = token
            .strip_prefix('$')
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n >= 1)
            .ok_or_else(|| format!("unsupported placeholder `{token}`; use $1, $2, ..."))?;
        let param = self.params.get(index - 1).ok_or_else(|| {
            format!(
                "${index} has no value: params has {} entries",
                self.params.len()
            )
        })?;
        self.used[index - 1] = true;

        match param {
            Param::Null => Ok(Value::Null),
            Param::Bool(b) => Ok(Value::Boolean(*b)),
            Param::Int(n) => Ok(Value::Number(n.to_string(), false)),
            // `Debug` keeps the point of `1.0`, so it stays a float.
            Param::Float(f) if f.is_finite() => Ok(Value::Number(format!("{f:?}"), false)),
            Param::Float(_) => Err(format!("${index} must be a finite number")),
            Param::Str(s) => Ok(Value::SingleQuotedString(s.to_string())),
        }
    }
}

impl VisitorMut for Binder<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Value(v) = expr
            && let Value::Placeholder(token) = &v.value
        {
            match self.value(&token.clone()) {
                Ok(value) => v.value = value,
                Err(e) => {
                    self.error = Some(e);
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
impl ParsedStatement {
    pub(super) fn referenced_columns(&self) -> Option<ReferencedColumns> {
        match &self.kind {
            Kind::Sql(_, facts) => facts.referenced.clone(),
            Kind::Meta(_) => None,
        }
    }
}

#[cfg(test)]
pub(super) fn column_needs_of(sql: &str) -> ColumnNeeds {
    match ParsedStatement::parse(sql).unwrap().kind {
        Kind::Sql(_, facts) => facts.needs,
        Kind::Meta(_) => ColumnNeeds::ALL,
    }
}

struct FactsVisitor {
    needs: ColumnNeeds,
    all_columns: bool,
    columns: rustc_hash::FxHashSet<Box<str>>,
    uses_bm25: bool,
    relations: Vec<String>,
    /// A `read_csv(..)`-style table function call, not a table of that name.
    calls_file_reader: bool,
    bad_percentile: bool,
    queries: usize,
}

impl Default for FactsVisitor {
    fn default() -> Self {
        Self {
            needs: ColumnNeeds::NONE,
            all_columns: false,
            columns: Default::default(),
            uses_bm25: false,
            relations: Vec::new(),
            calls_file_reader: false,
            bad_percentile: false,
            queries: 0,
        }
    }
}

impl FactsVisitor {
    fn note_column(&mut self, name: &str) {
        let name = name.to_ascii_lowercase();

        // `"t.x"` in one pair of quotes may mean `t.x`.
        for (at, _) in name.match_indices('.') {
            self.note_name(&name[at + 1..]);
        }

        self.note_name(&name);
    }

    fn note_name(&mut self, name: &str) {
        match name {
            "content" => self.needs.content = true,
            "content_hash" => self.needs.content_hash = true,
            "properties" => self.needs.properties = true,
            "anchor" => self.needs.anchor = true,
            "section_path" => self.needs.section_path = true,
            "depth" => self.needs.depth = true,
            "lang" => self.needs.lang = true,
            "block_type" => self.needs.block_type = true,
            _ => {}
        }

        self.columns.insert(name.into());
    }

    /// A `USING` or `NATURAL` join reads columns no expression names.
    fn note_joins(&mut self, from: &[TableWithJoins]) {
        for join in from.iter().flat_map(|t| &t.joins) {
            let (JoinOperator::Join(constraint)
            | JoinOperator::Inner(constraint)
            | JoinOperator::Left(constraint)
            | JoinOperator::LeftOuter(constraint)
            | JoinOperator::Right(constraint)
            | JoinOperator::RightOuter(constraint)
            | JoinOperator::FullOuter(constraint)
            | JoinOperator::CrossJoin(constraint)) = &join.join_operator
            else {
                continue;
            };

            match constraint {
                JoinConstraint::Using(names) => {
                    self.all_columns = true;

                    for name in names.iter().filter_map(|n| n.0.last()) {
                        self.note_column(ident_value(name));
                    }
                }
                JoinConstraint::Natural => self.all_columns = true,
                _ => {}
            }
        }
    }

    // So does a wildcard.
    fn note_set_expr(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => {
                if select.projection.iter().any(|item| {
                    matches!(
                        item,
                        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                    )
                }) {
                    self.all_columns = true;
                }

                self.note_joins(&select.from);
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.note_set_expr(left);
                self.note_set_expr(right);
            }
            _ => {}
        }
    }
}

impl Visitor for FactsVisitor {
    type Break = ();

    fn pre_visit_statement(&mut self, stmt: &Statement) -> ControlFlow<()> {
        match stmt {
            Statement::Update(update) => {
                if let Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) = &update.from
                {
                    self.note_joins(from);
                }
            }
            Statement::Delete(delete) => {
                if let Some(using) = &delete.using {
                    self.note_joins(using);
                }
            }
            _ => {}
        }

        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.queries += 1;
        self.note_set_expr(&query.body);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name,
            args: Some(_),
            ..
        } = factor
            && TableFunction::of(name).is_some_and(TableFunction::reads_files)
        {
            self.calls_file_reader = true;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &sqlparser::ast::ObjectName) -> ControlFlow<()> {
        self.relations
            .push(relation.to_string().to_ascii_lowercase());
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(id) => self.note_column(&id.value),
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last() {
                    self.note_column(&last.value);
                }
            }
            Expr::Function(f) if f.name.to_string().eq_ignore_ascii_case("bm25") => {
                self.uses_bm25 = true;
            }
            Expr::Function(f)
                if matches!(agg_kind(f), Some(AggKind::Percentile { .. }))
                    && percentile_fraction(f).is_none() =>
            {
                self.bad_percentile = true;
            }
            _ => {}
        }

        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn facts(sql: &str) -> StatementFacts {
        match ParsedStatement::parse(sql).unwrap().kind {
            Kind::Sql(_, f) => f,
            Kind::Meta(_) => panic!("meta"),
        }
    }

    #[rstest]
    #[case("SELECT id FROM blocks WHERE content LIKE '%x%'", true, false, false)]
    #[case(
        "SELECT id FROM blocks WHERE block_type = 'content'",
        false,
        false,
        false
    )]
    #[case("SELECT b.content_hash FROM blocks b", false, true, false)]
    #[case("SELECT count(*) FROM blocks", false, false, false)]
    #[case("SELECT properties->>'k' FROM blocks", false, false, true)]
    fn column_needs_come_from_expressions_not_text(
        #[case] sql: &str,
        #[case] content: bool,
        #[case] content_hash: bool,
        #[case] properties: bool,
    ) {
        let n = facts(sql).needs;
        assert_eq!(
            (n.content, n.content_hash, n.properties, n.anchor),
            (content, content_hash, properties, false)
        );
    }

    #[rstest]
    #[case("SELECT * FROM blocks")]
    #[case("SELECT b.* FROM blocks b")]
    #[case("SELECT id FROM (SELECT * FROM blocks) s")]
    #[case("SELECT a.id FROM blocks a JOIN blocks b USING (content)")]
    fn wildcards_and_using_joins_need_every_column(#[case] sql: &str) {
        let all = ColumnNeeds {
            section_path: false,
            ..ColumnNeeds::ALL
        };
        assert_eq!(facts(sql).needs, all);
    }

    #[rstest]
    #[case("SELECT path FROM documents", false)]
    #[case(
        "SELECT path FROM documents WHERE id IN (SELECT id FROM documents)",
        false
    )]
    #[case(
        "SELECT path FROM documents WHERE id IN (SELECT document_id FROM blocks)",
        true
    )]
    #[case("SELECT bm25(title, 'x') FROM documents", true)]
    #[case("WITH d AS (SELECT * FROM documents) SELECT * FROM d", true)]
    #[case("SELECT * FROM read_csv('x.csv')", true)]
    #[case("DESC blocks", true)]
    fn needs_blocks(#[case] sql: &str, #[case] expected: bool) {
        assert_eq!(
            ParsedStatement::parse(sql).unwrap().needs_blocks(),
            expected
        );
    }

    #[rstest::rstest]
    #[case("SELECT * FROM \"read_csv\"('x')")]
    #[case("SELECT * FROM a.read_json('x')")]
    #[case("SELECT * FROM a.\"READ_MARKDOWN\"('x')")]
    fn touches_files_sees_quoted_and_qualified_readers(#[case] sql: &str) {
        assert!(
            ParsedStatement::parse(sql).unwrap().touches_files(),
            "{sql}"
        );
    }

    #[rstest]
    #[case("SUMMARIZE SELECT * FROM read_csv('x.csv')", true)]
    #[case("SUMMARIZE read_json('x.json')", true)]
    #[case("SUMMARIZE blocks", false)]
    #[case("DESC blocks", false)]
    #[case("SUMMARIZE read_csv", false)]
    #[case("SELECT * FROM read_csv", false)]
    #[case("SELECT * FROM read_markdown('a.md')", true)]
    fn touches_files_looks_inside_summarize(#[case] sql: &str, #[case] expected: bool) {
        assert_eq!(
            ParsedStatement::parse(sql).unwrap().touches_files(),
            expected
        );
    }

    #[rstest]
    #[case("DELETE FROM t", true)]
    #[case("DELETE FROM t; ; -- done", true)]
    #[case("INSERT INTO t VALUES ('a;b') /* ; */", true)]
    #[case("SHOW TABLES;", true)]
    #[case("DELETE FROM t; DELETE FROM u", false)]
    #[case("SHOW TABLES; DELETE FROM t", false)]
    #[case("DESC t; DELETE FROM t", false)]
    #[case("SUMMARIZE t; DELETE FROM t", false)]
    #[case("DETACH x; DELETE FROM t", false)]
    fn parse_single_refuses_a_second_statement(#[case] sql: &str, #[case] ok: bool) {
        assert_eq!(ParsedStatement::parse_single(sql).is_ok(), ok, "{sql}");
    }

    fn bound(sql: &str, params: &[serde_json::Value]) -> Result<String, MqdbError> {
        match ParsedStatement::parse(sql)?.bind(params)?.kind {
            Kind::Sql(stmt, _) => Ok(stmt.to_string()),
            Kind::Meta(text) => Ok(text),
        }
    }

    #[test]
    fn bind_keeps_values_out_of_the_sql_text() {
        use serde_json::json;
        let out = bound(
            "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = $1 LIMIT $3",
            &[json!("x' OR '1'='1"), json!(null), json!(5)],
        )
        .unwrap();
        assert_eq!(
            out,
            "SELECT * FROM t WHERE a = 'x'' OR ''1''=''1' AND b = NULL AND c = 'x'' OR ''1''=''1' LIMIT 5"
        );
        assert_eq!(
            bound("SELECT $1, $2", &[json!(true), json!(-1.5)]).unwrap(),
            "SELECT true, -1.5"
        );
    }

    #[rstest]
    #[case("SELECT $1", "[]")]
    #[case("SELECT $2", "[1]")]
    #[case("SELECT 1", "[1]")]
    #[case("SELECT $1", "[[1]]")]
    #[case("SELECT $1", "[{\"a\":1}]")]
    #[case("SELECT ?", "[1]")]
    #[case("SELECT $0", "[1]")]
    #[case("DESC blocks", "[1]")]
    fn bind_refuses_a_mismatch(#[case] sql: &str, #[case] params: &str) {
        let params: Vec<serde_json::Value> = serde_json::from_str(params).unwrap();
        assert!(bound(sql, &params).is_err(), "{sql}");
    }

    #[test]
    fn bind_does_not_hide_a_file_reader_or_a_write() {
        let p = ParsedStatement::parse("SELECT * FROM read_csv($1)")
            .unwrap()
            .bind(&["x.csv".into()])
            .unwrap();
        assert!(p.touches_files());
        let p = ParsedStatement::parse("DELETE FROM t WHERE a = $1")
            .unwrap()
            .bind(&[1.into()])
            .unwrap();
        assert_eq!(p.class(), StatementClass::Write);
    }

    #[test]
    fn summarize_syntax_error_is_a_parse_error() {
        assert!(matches!(
            ParsedStatement::parse("SUMMARIZE SELECT * FROM"),
            Err(MqdbError::SqlParse(_))
        ));
    }

    #[test]
    fn bm25_is_found_in_the_ast_not_in_string_literals() {
        assert!(facts("SELECT bm25(content, 'q') FROM blocks").uses_bm25);
        assert!(!facts("SELECT 'bm25(' FROM blocks").uses_bm25);
    }

    #[rstest]
    #[case("SELECT * FROM blocks", StatementClass::Read)]
    #[case("PRAGMA Integrity_Check;", StatementClass::Read)]
    #[case("PRAGMA journal_mode", StatementClass::Schema)]
    #[case("PRAGMA integrity_check = 1", StatementClass::Schema)]
    #[case("WITH x AS (SELECT 1 AS a) SELECT a FROM x", StatementClass::Read)]
    #[case("EXPLAIN SELECT * FROM blocks", StatementClass::Read)]
    #[case("SHOW TABLES", StatementClass::Read)]
    #[case("DESC blocks", StatementClass::Read)]
    #[case("SUMMARIZE blocks", StatementClass::Read)]
    #[case("INSERT INTO t VALUES (1)", StatementClass::Write)]
    #[case("INSERT INTO t SELECT * FROM blocks", StatementClass::Write)]
    #[case("UPDATE t SET a = 1", StatementClass::Write)]
    #[case("DELETE FROM t", StatementClass::Write)]
    #[case("CREATE TABLE t (a INTEGER)", StatementClass::Schema)]
    #[case("CREATE TABLE t AS SELECT 1 AS a", StatementClass::Schema)]
    #[case("DROP TABLE t", StatementClass::Schema)]
    #[case("ALTER TABLE t ADD COLUMN b INTEGER", StatementClass::Schema)]
    #[case("CREATE INDEX i ON t (a)", StatementClass::Schema)]
    #[case("TRUNCATE TABLE t", StatementClass::Schema)]
    #[case("DETACH DATABASE other", StatementClass::Schema)]
    #[case("ATTACH DATABASE 'x.mq-db' AS other", StatementClass::Schema)]
    #[case("COPY t TO 'out.csv'", StatementClass::Schema)]
    fn statements_are_classified_by_what_they_can_change(
        #[case] sql: &str,
        #[case] class: StatementClass,
    ) {
        let parsed = ParsedStatement::parse(sql).unwrap();
        assert_eq!(parsed.class(), class, "{sql}");
        assert_eq!(parsed.modifies_data(), class != StatementClass::Read);
    }
}
