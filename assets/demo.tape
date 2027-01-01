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
Type "mq-db index assets/demo.md assets/query-guide.md assets/architecture.md --output /tmp/demo.mq-db"
Enter
Sleep 2s
Type "clear"
Enter
Sleep 500ms
Show

# Open the TUI
Type "mq-db tui --db /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 1.5s

# Browse documents
Type "j"
Sleep 1s
Type "j"
Sleep 1s
Type "d"
Sleep 1s
Type "u"
Sleep 1s

# SQL: block count per type
Type "i"
Sleep 500ms
Type "SELECT block_type, count(*) AS n FROM blocks GROUP BY block_type ORDER BY n DESC"
Sleep 500ms
Enter
Sleep 2.5s

# SQL: headings across all documents
Backspace@10ms 80
Type "SELECT depth, content FROM blocks WHERE block_type = 'heading' ORDER BY depth"
Sleep 500ms
Enter
Sleep 2.5s

# Full-text search
Backspace@10ms 77
Tab
Sleep 500ms
Type "interval index"
Sleep 500ms
Enter
Sleep 3s

# Back to the shell
Escape
Sleep 300ms
Type "q"
Sleep 700ms

# CLI: query files directly, no index needed
Type `mq-db sql --files 'assets/*.md' "SELECT block_type, count(*) AS n FROM blocks GROUP BY ALL ORDER BY n DESC"`
Sleep 500ms
Enter
Sleep 2.5s

# CLI: store statistics
Type "mq-db stats --db /tmp/demo.mq-db"
Sleep 500ms
Enter
Sleep 3.5s
