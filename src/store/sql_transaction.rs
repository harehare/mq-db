use crate::{DocumentStore, MqdbError, ParsedStatement, QueryOutput};

/// Restores the state before a statement whose row count was wrong. Callers cannot
/// name savepoints of their own in [`SqlTransaction`], so it hides none.
const ROW_COUNT_SAVEPOINT: &str = "expect_rows";

/// The open transaction of [`DocumentStore::transaction`].
pub struct SqlTransaction<'a> {
    store: &'a mut DocumentStore,
    committed: bool,
}

impl SqlTransaction<'_> {
    /// Runs `sql` inside the transaction; reads see its changes.
    pub fn execute(&mut self, sql: &str) -> Result<QueryOutput, MqdbError> {
        self.execute_parsed(&ParsedStatement::parse(sql)?)
    }

    /// [`execute`](Self::execute) for a parsed statement, such as one with
    /// parameters bound. A statement that breaks its
    /// [`expect_rows`](ParsedStatement::expect_rows) fails and changes nothing.
    ///
    /// `BEGIN`, `COMMIT` and the like are refused, and so are `ATTACH`, `DETACH` and
    /// `COPY`, which a rollback could not undo.
    pub fn execute_parsed(&mut self, stmt: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        if stmt.is_transaction_control() {
            return Err(MqdbError::SqlExec(
                "the transaction is ended by returning from its closure".into(),
            ));
        }

        if stmt.escapes_transaction() {
            return Err(MqdbError::SqlExec(
                "ATTACH, DETACH and COPY are not allowed in a transaction, which could not undo them"
                    .into(),
            ));
        }

        if !stmt.expects_rows() {
            return self.store.execute_parsed_mut(stmt);
        }

        let session = self.store.write_session;
        self.store.add_savepoint(session, ROW_COUNT_SAVEPOINT)?;
        let result = self
            .store
            .execute_parsed_mut(stmt)
            .and_then(|out| stmt.check_expected_rows(&out).map(|()| out));

        if matches!(result, Err(MqdbError::UnexpectedRows { .. })) {
            self.store.roll_back_to(session, ROW_COUNT_SAVEPOINT)?;
        }

        self.store.release_savepoint(session, ROW_COUNT_SAVEPOINT)?;
        result
    }
}

impl Drop for SqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            // Fails only if the transaction is already gone.
            let _ = self.store.execute_sql_mut("ROLLBACK");
        }
    }
}

impl DocumentStore {
    /// Runs `f` in a transaction: commits if it returns `Ok`, and rolls back if it
    /// returns `Err`, panics or the commit fails.
    ///
    /// ```
    /// # use mq_db::{DocumentStore, MqdbError};
    /// let mut store = DocumentStore::new();
    /// store.transaction(|tx| {
    ///     tx.execute("CREATE TABLE notes (body TEXT)")?;
    ///     tx.execute("INSERT INTO notes VALUES ('hello')")?;
    ///     Ok::<_, MqdbError>(())
    /// })?;
    /// # Ok::<(), MqdbError>(())
    /// ```
    pub fn transaction<T, E: From<MqdbError>>(
        &mut self,
        f: impl FnOnce(&mut SqlTransaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.execute_sql_mut("BEGIN")?;

        let mut tx = SqlTransaction {
            store: self,
            committed: false,
        };
        let value = f(&mut tx)?;
        tx.store.execute_sql_mut("COMMIT")?;
        tx.committed = true;

        Ok(value)
    }
}
