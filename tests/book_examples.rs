//! Runs the SQL examples in the book and checks their printed output.
//!
//! A page opts in with `<!-- verify: handbook -->`. On such a page every
//! ` ```sql ` block that is directly followed by a ` ```text ` block is run with
//! `mq-db sql --files 'handbook/**/*.md'` against a fresh copy of
//! `docs/books/examples/handbook`, and the output must match the text block.
//!
//! `UPDATE_BOOK=1 cargo test --test book_examples` rewrites the text blocks
//! with the actual output instead of failing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MARKER: &str = "<!-- verify: handbook -->";

struct Example {
    sql: String,
    expected: String,
    /// Line range of the expected output, excluding its fences.
    output_lines: std::ops::Range<usize>,
    line: usize,
}

fn book_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/books")
}

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();

        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "md") {
            out.push(path);
        }
    }
}

fn fence_lang(line: &str) -> Option<&str> {
    line.strip_prefix("```")
        .map(|info| info.split([',', ' ']).next().unwrap_or("").trim())
}

fn examples(lines: &[&str]) -> Vec<Example> {
    let mut found = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        if fence_lang(lines[i]) != Some("sql") {
            i += 1;
            continue;
        }

        let start = i;
        let sql_end = (i + 1..lines.len())
            .find(|&j| lines[j].starts_with("```"))
            .expect("unclosed sql fence");
        let mut j = sql_end + 1;

        while j < lines.len() && lines[j].trim().is_empty() {
            j += 1;
        }

        if j < lines.len() && fence_lang(lines[j]) == Some("text") {
            let out_end = (j + 1..lines.len())
                .find(|&k| lines[k].starts_with("```"))
                .expect("unclosed text fence");
            found.push(Example {
                sql: lines[start + 1..sql_end].join("\n"),
                expected: lines[j + 1..out_end].join("\n"),
                output_lines: j + 1..out_end,
                line: start + 1,
            });
            i = out_end + 1;
        } else {
            i = sql_end + 1;
        }
    }

    found
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();

    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let dest = to.join(path.file_name().unwrap());

        if path.is_dir() {
            copy_dir(&path, &dest);
        } else {
            fs::copy(&path, &dest).unwrap();
        }
    }
}

fn run(sql: &str) -> String {
    let work = tempfile::tempdir().unwrap();
    copy_dir(
        &book_root().join("examples/handbook"),
        &work.path().join("handbook"),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_mq-db"))
        .current_dir(work.path())
        .args(["sql", "--files", "handbook/**/*.md", "--write-back", sql])
        .output()
        .unwrap();
    let text = if out.status.success() {
        out.stdout
    } else {
        out.stderr
    };
    String::from_utf8(text).unwrap().trim_end().to_string()
}

#[test]
#[cfg_attr(windows, ignore = "the book assumes `/` in document paths")]
fn book_examples_match_their_output() {
    let update = std::env::var_os("UPDATE_BOOK").is_some();
    let mut pages = Vec::new();
    markdown_files(&book_root().join("src"), &mut pages);
    pages.sort();

    let mut checked = 0;
    let mut failures = Vec::new();

    for page in pages {
        let source = fs::read_to_string(&page).unwrap();

        if !source.contains(MARKER) {
            continue;
        }

        let mut lines: Vec<String> = source.lines().map(str::to_string).collect();
        let found = examples(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        // Splice from the bottom so earlier line ranges stay valid.
        for ex in found.iter().rev() {
            checked += 1;
            let actual = run(&ex.sql);

            if actual == ex.expected.trim_end() {
                continue;
            }

            if update {
                lines.splice(ex.output_lines.clone(), actual.lines().map(str::to_string));
            } else {
                failures.push(format!(
                    "{}:{}\n--- expected\n{}\n--- actual\n{}\n",
                    page.display(),
                    ex.line,
                    ex.expected,
                    actual
                ));
            }
        }

        if update {
            let mut updated = lines.join("\n");
            updated.push('\n');

            if updated != source {
                fs::write(&page, updated).unwrap();
            }
        }
    }

    assert!(
        checked > 0,
        "no verified examples found under docs/books/src"
    );
    assert!(
        failures.is_empty(),
        "{} book example(s) out of date; rerun with UPDATE_BOOK=1 to refresh\n\n{}",
        failures.len(),
        failures.join("\n")
    );
}
