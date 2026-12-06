//! Markdown file discovery helper shared by the `mq-db` CLI and other
//! front-ends (e.g. `mq-mcp`'s `db_index` tool) that index files/directories
//! given by the caller.

use std::path::{Path, PathBuf};

/// Collects every `.md`/`.markdown` file among `paths`, descending into
/// directories (recursively when `recursive` is `true`). Paths that don't
/// exist are skipped with a warning printed to stderr; non-Markdown files
/// passed explicitly are silently skipped.
pub fn collect_markdown_files(paths: &[PathBuf], recursive: bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_file() {
            if is_markdown(path) {
                files.push(path.clone());
            }
        } else if path.is_dir() {
            collect_dir(path, recursive, &mut files);
        } else {
            eprintln!("Warning: {} does not exist, skipping", path.display());
        }
    }
    files
}

fn collect_dir(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_file() && is_markdown(&path) {
            out.push(path);
        } else if path.is_dir() && recursive {
            collect_dir(&path, recursive, out);
        }
    }
}

fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md") | Some("markdown")
    )
}

/// Expands `pattern` into the Markdown files it names, sorted: a file, a
/// directory (searched recursively), or a glob where `*` and `?` match within
/// one path segment and `**` matches any number of segments.
pub fn expand_markdown_glob(pattern: &str) -> Result<Vec<PathBuf>, crate::MqdbError> {
    if !pattern.contains(['*', '?']) {
        let path = PathBuf::from(pattern);
        if !path.exists() {
            return Err(crate::MqdbError::SqlExec(format!(
                "no such file or directory: {pattern}"
            )));
        }
        let mut files = collect_markdown_files(&[path], true);
        files.sort();
        return Ok(files);
    }

    // Walk from the deepest directory that has no glob characters.
    let normalized = pattern.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').collect();
    let literal = segments
        .iter()
        .take_while(|s| !s.contains(['*', '?']))
        .count();
    let base = if literal == 0 {
        PathBuf::from(".")
    } else {
        let joined = segments[..literal].join("/");
        PathBuf::from(if joined.is_empty() { "/" } else { &joined })
    };
    let matcher = glob_regex(&segments[literal..].join("/"))?;

    let mut candidates = Vec::new();
    collect_dir(&base, true, &mut candidates);
    let mut files: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|p| {
            p.strip_prefix(&base)
                .ok()
                .and_then(|rel| rel.to_str())
                .is_some_and(|rel| matcher.is_match(&rel.replace('\\', "/")))
        })
        .collect();
    files.sort();
    Ok(files)
}

fn glob_regex(glob: &str) -> Result<regex::Regex, crate::MqdbError> {
    let mut re = String::from("^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                // `**/` also matches zero directories.
                if chars.peek() == Some(&'/') {
                    chars.next();
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    re.push('$');
    regex::Regex::new(&re)
        .map_err(|e| crate::MqdbError::SqlExec(format!("invalid glob '{glob}': {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_segments_and_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for p in [
            "a.md",
            "b.txt",
            "sub/c.md",
            "sub/deep/d.markdown",
            "other/e.md",
        ] {
            let path = root.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "# x\n").unwrap();
        }
        let names = |pattern: &str| -> Vec<String> {
            expand_markdown_glob(&format!("{}/{pattern}", root.display()))
                .unwrap()
                .into_iter()
                .map(|p| {
                    p.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect()
        };
        assert_eq!(names("*.md"), ["a.md"]);
        assert_eq!(names("**/*.md"), ["a.md", "other/e.md", "sub/c.md"]);
        assert_eq!(names("sub/**/*"), ["sub/c.md", "sub/deep/d.markdown"]);
        assert_eq!(names("s?b/*.md"), ["sub/c.md"]);
        assert_eq!(names("sub"), ["sub/c.md", "sub/deep/d.markdown"]);
        assert!(expand_markdown_glob(&root.join("missing.md").to_string_lossy()).is_err());
    }
}
