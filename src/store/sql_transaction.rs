use crate::{DocumentStore, MqdbError, ParsedStatement, QueryOutput};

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
    /// parameters bound. `BEGIN`, `COMMIT` and `ROLLBACK` are refused.
    pub fn execute_parsed(&mut self, stmt: &ParsedStatement) -> Result<QueryOutput, MqdbError> {
        if stmt.is_transaction_control() {
            return Err(MqdbError::SqlExec(
                "the transaction is ended by returning from its closure".into(),
            ));
        }

        self.store.execute_parsed_mut(stmt)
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
