//! The interactive prompt.

use std::io::{BufRead, Write};

use mq_db::{DocumentStore, MqEngine, SqlEngine};

use crate::cli::*;

/// Whether `sql` writes to Markdown files and so needs `--write-back`.
pub(crate) fn is_write_statement(sql: &str) -> bool {
    mq_db::sql::statement_needs_write_back(sql)
}

pub(crate) fn run_repl(
    mut store: DocumentStore,
    initial_mode: ReplMode,
    write_back: bool,
) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut mode = initial_mode;
    let session = DocumentStore::new_session_id();

    println!("mq-db  (.help for commands  .quit to exit)");
    println!(
        "mode: {}  (.mode mq | .mode sql){}\n",
        mode,
        if write_back { "  [write-back: on]" } else { "" }
    );

    loop {
        print!("{}> ", mode);
        std::io::stdout().flush()?;

        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => anyhow::bail!("Read error: {}", e),
        }
        let input = line.trim();

        if input.is_empty() {
            continue;
        }

        match input {
            ".quit" | ".exit" | "\\q" => break,
            ".help" => print_repl_help(),
            ".mode mq" => {
                mode = ReplMode::Mq;
                println!("→ mq mode");
            }
            ".mode sql" => {
                mode = ReplMode::Sql;
                println!("→ sql mode");
            }
            _ => match mode {
                ReplMode::Sql if !write_back && is_write_statement(input) => {
                    eprintln!(
                        "error: UPDATE/DELETE would write back to the source Markdown file; restart with --write-back to allow this."
                    );
                }
                ReplMode::Sql if write_back => match store.execute_sql_mut(input) {
                    Ok(out) => print!("{}", out.to_table()),
                    Err(e) => eprintln!("error: {}", e),
                },
                ReplMode::Sql => {
                    match SqlEngine::with_session(&store, session).and_then(|e| e.execute(input)) {
                        Ok(out) => print!("{}", out.to_table()),
                        Err(e) => eprintln!("error: {}", e),
                    }
                }
                ReplMode::Mq => match MqEngine::eval_store(input, &store) {
                    Ok(results) => {
                        if results.is_empty() {
                            println!("(no results)");
                        } else {
                            for r in results {
                                println!("{}", r);
                            }
                        }
                    }
                    Err(e) => eprintln!("error: {}", e),
                },
            },
        }
    }

    println!("bye");
    Ok(())
}

pub(crate) fn print_repl_help() {
    println!(
        r#"
  .mode sql    switch to SQL mode
  .mode mq     switch to mq mode
  .quit        exit

  SQL examples
    SELECT block_type, count(*) FROM blocks GROUP BY block_type;
    SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY pre;
    SELECT b.content FROM blocks b
      WHERE under(b.pre, b.post,
        (SELECT pre FROM blocks WHERE content = 'Architecture'),
        (SELECT post FROM blocks WHERE content = 'Architecture'));
    ATTACH DATABASE 'other.mq-db' AS other;
    SELECT * FROM blocks JOIN other.blocks o ON blocks.block_type = o.block_type;
    DETACH other;

  mq examples
    .h1
    .code
    select(.block_type == "heading")
"#
    );
}
