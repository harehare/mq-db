# Run from the repository root after `cargo build --release`:
#   vhs assets/demo.tape && cp assets/demo.gif docs/assets/demo.gif
Output "assets/demo.gif"

Require echo

Set Shell "zsh"
Set FontSize 16
Set Width 1200
Set Height 700
Set TypingSpeed 40ms
Set FontFamily "JetBrainsMonoNL Nerd Font Mono"
Set Padding 16
Set WindowBar Colorful
Set Framerate 20

Hide
Type `export PATH="$PWD/target/release:$PATH"`
Enter
Type "rm -f /tmp/demo.mq-db /tmp/demo.mq-db.wal"
Enter
Type "clear"
Enter
Show

# Index multiple Markdown files at once
Type "mq-db index assets/demo.md assets/query-guide.md assets/architecture.md --output /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 2s

# List indexed documents
Type "mq-db list --db /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 2s

# SQL: block count per document (cross-file)
Type `mq-db sql "SELECT d.path, count(*) AS blocks FROM blocks b JOIN documents d ON d.id = b.document_id GROUP BY d.path" --db /tmp/demo.mq-db`
Sleep 500ms
Enter
Sleep 2.5s

# SQL: H1 headings across all documents
Type `mq-db sql "SELECT d.path, b.content FROM blocks b JOIN documents d ON d.id = b.document_id WHERE b.block_type = 'heading' AND b.depth = 1" --db /tmp/demo.mq-db`
Sleep 500ms
Enter
Sleep 2.5s

# Stats across all documents
Type "mq-db stats --db /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 2.5s

# TUI: interactive exploration
Type "mq-db tui --db /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 2s

# Browse documents
Type "j"
Sleep 1s
Type "j"
Sleep 1s

# Full-text search
Tab
Sleep 500ms
Type "i"
Sleep 500ms
Type "interval index"
Sleep 500ms
Enter
Sleep 2.5s

# Switch to SQL
Tab
Backspace@20ms 14
Sleep 500ms
Type "SELECT block_type, count(*) AS n FROM blocks GROUP BY block_type ORDER BY n DESC"
Sleep 500ms
Enter
Sleep 3s

# Quit
Escape
Sleep 500ms
Type "q"
Sleep 1s
