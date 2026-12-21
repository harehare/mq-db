//! The interactive prompt.

use std::io::{BufRead, Write};

use mq_db::{DocumentStore, SqlEngine};

/// Whether `sql` writes to Markdown files and so needs `--write-back`.
pub(crate) fn is_write_statement(sql: &str) -> bool {
    mq_db::sql::statement_needs_write_back(sql)
}

pub(crate) fn run_repl(mut store: DocumentStore, write_back: bool) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let session = DocumentStore::new_session_id();

    println!("mq-db  (.help for commands  .quit to exit)");

    if write_back {
        println!("[write-back: on]\n");
    }

    loop {
        print!("sql> ");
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
            _ if !write_back && is_write_statement(input) => {
                eprintln!(
                    "error: UPDATE/DELETE would write back to the source Markdown file; restart with --write-back to allow this."
                );
            }
            _ if write_back => match store.execute_sql_mut(input) {
                Ok(out) => print!("{}", out.to_table()),
                Err(e) => eprintln!("error: {}", e),
            },
            _ => match SqlEngine::with_session(&store, session).and_then(|e| e.execute(input)) {
                Ok(out) => print!("{}", out.to_table()),
                Err(e) => eprintln!("error: {}", e),
            },
        }

        if let Err(e) = store.auto_vacuum() {
            eprintln!("mq-db: auto-vacuum failed: {e}");
        }
    }

    println!("bye");
    Ok(())
}

pub(crate) fn print_repl_help() {
    println!(
        r#"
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
"#
    );
}
