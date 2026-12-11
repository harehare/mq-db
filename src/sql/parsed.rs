//! A statement parsed once and analysed from its AST, so callers that first
//! ask "does this need block data?" or "does this write Markdown?" and then
//! run it never parse the SQL text again.

use super::copy::writes_files;
use super::rows::ColumnNeeds;
use super::write_back::statement_writes_markdown;
use crate::MqdbError;
use sqlparser::ast::{
    Expr, JoinConstraint, JoinOperator, Query, SelectItem, SetExpr, Statement, TableFactor, Visit,
    Visitor,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use std::ops::ControlFlow;

/// A SQL statement ready to run with [`SqlEngine::execute_parsed`](super::SqlEngine::execute_parsed)
/// or [`DocumentStore::execute_parsed_mut`](crate::DocumentStore::execute_parsed_mut).
#[derive(Debug, Clone)]
pub struct ParsedStatement {
    pub(super) kind: Kind,
}

#[derive(Debug, Clone)]
pub(super) enum Kind {
    /// `DESC`, `SUMMARIZE`, `SHOW TABLES`, `SHOW INDEXES` and `DETACH`, which the parser
    /// does not read the way mq-db means them. Holds the trimmed text.
    Meta(String),
    Sql(Box<Statement>, StatementFacts),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct StatementFacts {
    pub(super) needs: ColumnNeeds,
    pub(super) uses_bm25: bool,
    reads_only_documents: bool,
    touches_files: bool,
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
    /// Parses the first statement of `sql`.
    pub fn parse(sql: &str) -> Result<Self, MqdbError> {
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
            });
        }
        super::nesting::check(sql)?;
        let stmt = Parser::parse_sql(&GenericDialect {}, sql)
            .map_err(|e| MqdbError::SqlParse(e.to_string()))?
            .into_iter()
            .next()
            .ok_or_else(|| MqdbError::SqlParse("empty query".into()))?;
        let facts = StatementFacts::of(&stmt);
        Ok(Self {
            kind: Kind::Sql(Box::new(stmt), facts),
        })
    }

    /// Whether running this needs block data loaded. `false` only for a
    /// query that reads nothing but `documents`.
    pub fn needs_blocks(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => true,
            Kind::Sql(_, facts) => !facts.reads_only_documents,
        }
    }

    /// Whether this statement can change data or schema: anything but a plain
    /// query, `EXPLAIN`, `DESC`, `SUMMARIZE` and `SHOW`. (`DETACH` counts, since
    /// it changes what the session can see.) A server that is not writable
    /// refuses these.
    pub fn modifies_data(&self) -> bool {
        self.class() != StatementClass::Read
    }

    /// What kind of change this statement can make. Only plain queries,
    /// `EXPLAIN`, `DESC`, `SUMMARIZE` and `SHOW` are [`StatementClass::Read`],
    /// and only `INSERT`, `UPDATE` and `DELETE` are [`StatementClass::Write`];
    /// everything else (including anything not recognised) is
    /// [`StatementClass::Schema`], so a new kind of statement is refused to the
    /// narrower keys until it is classified here.
    pub fn class(&self) -> StatementClass {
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

    /// Whether the outcome of this change depends on rows already stored
    /// (`UPDATE`/`DELETE` filters, `INSERT .. SELECT`, `CREATE TABLE .. AS`).
    /// Its result (a row count, an error) then reveals data, so a key allowed
    /// to change data but not to read it must be refused.
    pub fn reads_existing_data(&self) -> bool {
        match &self.kind {
            Kind::Meta(_) => false,
            Kind::Sql(stmt, _) => match &**stmt {
                Statement::Insert(i) => i
                    .source
                    .as_ref()
                    .is_some_and(|q| !matches!(*q.body, sqlparser::ast::SetExpr::Values(_))),
                Statement::Update(_) | Statement::Delete(_) => true,
                Statement::CreateTable(c) => c.query.is_some(),
                Statement::CreateView { .. } => true,
                _ => false,
            },
        }
    }

    /// Whether running this reads or writes files named in the SQL itself
    /// (`read_csv()`, `read_json()`, `read_markdown()`, `COPY ... TO 'file'`,
    /// `ATTACH DATABASE`).
    /// A server taking SQL from remote clients should refuse these.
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
        let is_plain_query = matches!(stmt, Statement::Query(q) if q.with.is_none());
        Self {
            needs: if v.all_columns {
                ColumnNeeds::ALL
            } else {
                v.needs
            },
            uses_bm25: v.uses_bm25,
            reads_only_documents: is_plain_query
                && !v.uses_bm25
                && v.relations.iter().all(|r| r == "documents"),
            touches_files: writes_files(stmt)
                || matches!(stmt, Statement::AttachDatabase { .. })
                || v.calls_file_reader,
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
    uses_bm25: bool,
    relations: Vec<String>,
    /// A `read_csv(..)`-style table function call, not a table of that name.
    calls_file_reader: bool,
}

impl Default for FactsVisitor {
    fn default() -> Self {
        Self {
            needs: ColumnNeeds::NONE,
            all_columns: false,
            uses_bm25: false,
            relations: Vec::new(),
            calls_file_reader: false,
        }
    }
}

impl FactsVisitor {
    fn note_column(&mut self, name: &str) {
        match name.to_ascii_lowercase().as_str() {
            "content" => self.needs.content = true,
            "content_hash" => self.needs.content_hash = true,
            "properties" => self.needs.properties = true,
            "anchor" => self.needs.anchor = true,
            _ => {}
        }
    }

    // A wildcard, `USING` or `NATURAL` join reads columns no expression names.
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
                let implicit_join = select.from.iter().flat_map(|t| &t.joins).any(|j| {
                    matches!(
                        &j.join_operator,
                        JoinOperator::Join(c)
                            | JoinOperator::Inner(c)
                            | JoinOperator::Left(c)
                            | JoinOperator::LeftOuter(c)
                            | JoinOperator::Right(c)
                            | JoinOperator::RightOuter(c)
                            | JoinOperator::FullOuter(c)
                            if matches!(c, JoinConstraint::Using(_) | JoinConstraint::Natural)
                    )
                });
                if implicit_join {
                    self.all_columns = true;
                }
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

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.note_set_expr(&query.body);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name,
            args: Some(_),
            ..
        } = factor
            && matches!(
                name.to_string().to_ascii_lowercase().as_str(),
                "read_csv" | "read_json" | "read_markdown"
            )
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
        assert_eq!(facts(sql).needs, ColumnNeeds::ALL);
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
