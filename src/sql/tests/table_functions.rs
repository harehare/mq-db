use super::*;

// read_csv() / read_json() table functions

#[test]
fn read_csv_selects_rows_with_header_as_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "people.csv",
        "name,age\n\"Ann, B\",30\n\"She said \"\"hi\"\"\",25\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age FROM read_csv('{}') ORDER BY age",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["She said \"hi\"".to_string(), "25".to_string()],
            vec!["Ann, B".to_string(), "30".to_string()],
        ]
    );
}

#[test]
fn read_csv_supports_numeric_where_and_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "people.csv", "name,age\nAnn,30\nCarl,25\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age + 1 FROM read_csv('{}') WHERE age > 26",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["Ann".to_string(), "31".to_string()]]
    );
}

#[rstest]
#[case("007", "007")]
#[case("-012", "-012")]
#[case("nan", "nan")]
#[case("Inf", "Inf")]
#[case("123456789012345678901234567890", "123456789012345678901234567890")]
#[case("1.50", "1.5")]
#[case("0.5", "0.5")]
#[case("-3", "-3")]
#[case("0.1234567890123456789", "0.1234567890123456789")]
#[case("1e-999", "1e-999")]
#[case("3.14159265358979", "3.14159265358979")]
#[case("0.0", "0")]
fn read_csv_keeps_text_a_number_would_change(#[case] field: &str, #[case] shown: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "codes.csv", &format!("code\n{field}\n"));
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!("SELECT code FROM read_csv('{}')", path.display()))
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec![shown.to_string()]]);
}

#[test]
fn read_csv_pads_ragged_rows_with_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "ragged.csv", "a,b,c\n1,2,3\n4\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT a, b, c FROM read_csv('{}') ORDER BY a",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["1".to_string(), "2".to_string(), "3".to_string()],
            vec!["4".to_string(), "NULL".to_string(), "NULL".to_string()],
        ]
    );
}

#[test]
fn read_csv_rejects_missing_file_with_clear_error() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT * FROM read_csv('/no/such/file.csv')")
        .unwrap_err();
    assert!(err.to_string().contains("read_csv"));
}

#[test]
fn read_json_selects_rows_from_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "people.jsonl",
        "{\"name\":\"Ann\",\"age\":30,\"active\":true}\n{\"name\":\"Carl\",\"age\":25,\"active\":false}\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age, active FROM read_json('{}') WHERE age > 26",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "Ann".to_string(),
            "30".to_string(),
            "true".to_string()
        ]]
    );
}

#[test]
fn read_json_unions_columns_across_varying_objects() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "mixed.jsonl",
        "{\"name\":\"Ann\",\"age\":30}\n{\"name\":\"Carl\",\"city\":\"NYC\"}\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age, city FROM read_json('{}') ORDER BY name",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["Ann".to_string(), "30".to_string(), "NULL".to_string()],
            vec!["Carl".to_string(), "NULL".to_string(), "NYC".to_string()],
        ]
    );
}

#[test]
fn read_json_rejects_non_object_line_with_line_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "bad.jsonl", "{\"a\":1}\n[1,2,3]\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(&format!("SELECT * FROM read_json('{}')", path.display()))
        .unwrap_err();
    assert!(err.to_string().contains("line 2"));
}

#[test]
fn read_csv_works_inside_create_table_as_select() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "people.csv", "name,age\nAnn,30\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "CREATE TABLE people AS SELECT * FROM read_csv('{}')",
            path.display()
        ))
        .unwrap();
    let out = engine.execute("SELECT name FROM people").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Ann".to_string()]]);
}

#[test]
fn read_table_function_rejects_unknown_name() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT * FROM read_parquet('/tmp/x.parquet')")
        .unwrap_err();
    assert!(err.to_string().contains("unknown table function"));
}

#[test]
fn read_markdown_queries_files_without_an_index() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("a.md"), "# Alpha\n\nfirst\n").unwrap();
    std::fs::write(
        dir.path().join("sub/b.md"),
        "# Beta\n\n```rust\nfn x() {}\n```\n",
    )
    .unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let pattern = format!("{}/**/*.md", dir.path().display());

    let out = engine
        .execute(&format!(
            "SELECT m.content, m.depth FROM read_markdown('{pattern}') m \
             WHERE m.block_type = 'heading' ORDER BY m.content"
        ))
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::str("Alpha"), Value::Int(1)],
            vec![Value::str("Beta"), Value::Int(1)]
        ]
    );

    let out = engine
        .execute(&format!(
            "SELECT path FROM read_markdown('{pattern}') WHERE lang = 'rust'"
        ))
        .unwrap();
    assert!(out.text_rows()[0][0].ends_with("b.md"), "{:?}", out.rows);
}

#[test]
fn read_markdown_reparses_only_when_files_change() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!(
        "SELECT content FROM read_markdown('{}/*.md') WHERE block_type = 'heading'",
        dir.path().display()
    );
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");
    std::fs::write(&file, "# Beta changed\n").unwrap();
    assert_eq!(
        engine.execute(&sql).unwrap().text_rows()[0][0],
        "Beta changed"
    );
}

#[test]
fn read_markdown_detects_same_size_edit_with_unchanged_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!(
        "SELECT content FROM read_markdown('{}/*.md')",
        dir.path().display()
    );
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");

    std::fs::write(&file, "# Bravo\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Bravo");
}

#[cfg(unix)]
#[test]
fn read_markdown_does_not_serve_cache_after_read_access_is_revoked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!("SELECT content FROM read_markdown('{}')", file.display());
    engine.execute(&sql).unwrap();

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads regardless of the mode.
    if std::fs::File::open(&file).is_err() {
        assert!(engine.execute(&sql).is_err());
    }
}

#[test]
fn unnest_expands_json_arrays_laterally() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [rust, db]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    store
        .add_str_with_path("---\ntags: [db]\n---\n# Two\n", Some("two.md".into()))
        .unwrap();
    store
        .add_str_with_path("# Three\n", Some("three.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute(
            "SELECT t.tag, count(*) AS n FROM documents d, UNNEST(d.tags) AS t(tag) \
             GROUP BY t.tag ORDER BY n DESC, t.tag",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["db", "2"], vec!["rust", "1"]]);

    let out = engine
        .execute(
            "SELECT d.path, t.tag FROM documents d LEFT JOIN UNNEST(d.tags) AS t(tag) ON true \
             WHERE t.tag IS NULL",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["three.md", "NULL"]]);

    let out = engine
        .execute("SELECT u.v, u.n FROM UNNEST('[10, \"x\", null]') WITH ORDINALITY AS u(v, n)")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::Int(10), Value::Int(1)],
            vec![Value::str("x"), Value::Int(2)],
            vec![Value::Null, Value::Int(3)],
        ]
    );
    assert!(engine.execute("SELECT * FROM UNNEST('nope')").is_err());
}

#[test]
fn copy_to_writes_files_in_the_requested_format() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nbody, with comma\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("out.csv");
    let out = engine
        .execute(&format!(
            "COPY (SELECT block_type, content FROM blocks ORDER BY pre) TO '{}'",
            csv.display()
        ))
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::Int(2)]]);
    assert_eq!(
        std::fs::read_to_string(&csv).unwrap(),
        "block_type,content\nheading,Title\nparagraph,\"body, with comma\"\n"
    );

    let json = dir.path().join("out.data");
    engine
        .execute(&format!(
            "COPY (SELECT depth FROM blocks WHERE block_type = 'heading') TO '{}' (FORMAT ndjson)",
            json.display()
        ))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&json).unwrap(), "{\"depth\":1}\n");

    assert!(
        crate::sql::ParsedStatement::parse(&format!("COPY blocks TO '{}'", csv.display()))
            .unwrap()
            .touches_files()
    );
    assert!(engine.execute("COPY blocks FROM 'x.csv'").is_err());
}

#[test]
fn unnest_of_an_outer_column_inside_a_subquery_is_correlated() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [rust, db]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    store
        .add_str_with_path("---\ntags: [web]\n---\n# Two\n", Some("two.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute(
            "SELECT path FROM documents d WHERE EXISTS \
             (SELECT 1 FROM UNNEST(d.tags) AS t(tag) WHERE t.tag = 'db')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["one.md"]]);

    let out = engine
        .execute(
            "SELECT path FROM documents d WHERE NOT EXISTS \
             (SELECT 1 FROM UNNEST(d.tags) AS t(tag) WHERE t.tag = 'db')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["two.md"]]);
}

#[test]
fn deny_files_blocks_every_path_to_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("secret.csv");
    std::fs::write(&csv, "a\n1\n").unwrap();
    let out_path = dir.path().join("out.csv");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap().deny_files();
    for sql in [
        format!("SELECT * FROM read_csv('{}')", csv.display()),
        format!("SUMMARIZE SELECT * FROM read_csv('{}')", csv.display()),
        format!(
            "SELECT * FROM (SELECT * FROM read_json('{}')) s",
            csv.display()
        ),
        format!("COPY (SELECT 1) TO '{}'", out_path.display()),
        format!("ATTACH DATABASE '{}' AS x", csv.display()),
    ] {
        assert!(engine.execute(&sql).is_err(), "{sql}");
    }
    assert!(!out_path.exists());

    let open = SqlEngine::new(&store).unwrap();
    open.execute(&format!(
        "CREATE VIEW v AS SELECT * FROM read_csv('{}')",
        csv.display()
    ))
    .unwrap();
    assert!(open.execute("SELECT * FROM v").is_ok());
    assert!(engine.execute("SELECT * FROM v").is_err());
}

#[test]
fn whole_table_copy_keeps_lazily_loaded_columns() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for sql in [
        "COPY blocks TO '{}'",
        "COPY blocks (block_type, content) TO '{}'",
    ] {
        let path = dir.path().join("blocks.json");
        engine
            .execute(&sql.replace("{}", &path.display().to_string()))
            .unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"content\":\"Title\""),
            "{sql}"
        );
    }
}

#[test]
fn tsv_export_escapes_tabs_and_newlines() {
    let mut store = DocumentStore::new();
    store.add_str("```text\na\tb\nc\n```\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.tsv");
    engine
        .execute(&format!(
            "COPY (SELECT content FROM blocks WHERE block_type = 'code') TO '{}'",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "content\na\\tb\\nc\n"
    );
}

#[test]
fn unnest_join_applies_its_on_condition() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [api, ops]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT t.tag FROM documents d JOIN UNNEST(d.tags) AS t(tag) ON t.tag = 'api'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["api"]]);
    let out = engine
        .execute(
            "SELECT d.path, t.tag FROM documents d LEFT JOIN UNNEST(d.tags) AS t(tag) \
             ON t.tag = 'security'",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["one.md", "NULL"]]);
    assert!(
        engine
            .execute("SELECT 1 FROM documents d JOIN UNNEST(d.tags) AS t(tag) USING (tag)")
            .is_err()
    );
}

#[test]
fn read_markdown_bm25_ranks_by_term_frequency_without_a_store() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.md"),
        "widget widget widget gadget\n\nwidget plain filler text here\n\nunrelated words only\n",
    )
    .unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT content, bm25(content, 'widget') AS s FROM read_markdown('{}/*.md') \
             WHERE block_type = 'paragraph' ORDER BY s DESC",
            dir.path().display()
        ))
        .unwrap();
    let scores: Vec<f64> = out.rows.iter().map(|r| r[1].as_f64().unwrap()).collect();
    assert!(scores[0] > scores[1] && scores[1] > 0.0, "{scores:?}");
}

#[cfg(unix)]
#[rstest::rstest]
#[case("SELECT (SELECT title FROM read_csv('{}'))")]
#[case("SELECT title FROM read_csv('{}')")]
fn read_csv_reads_a_pipe_only_once(#[case] sql: &str) {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    // No child process: it would briefly inherit other tests' file locks.
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"title\nFrom pipe\n").unwrap();
    drop(writer);
    let sql = sql.replace("{}", &format!("/dev/fd/{}", reader.as_raw_fd()));

    let store = DocumentStore::new();
    let out = SqlEngine::new(&store).unwrap().execute(&sql).unwrap();

    assert_eq!(out.rows, vec![vec![Value::str("From pipe")]]);
}

#[rstest]
#[case("002")]
#[case("nan")]
#[case("123456789012345678901234567890")]
#[case("0.1234567890123456789")]
fn create_table_from_csv_keeps_text_and_numbers_apart(#[case] kept: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "amounts.csv", &format!("amount\n-16\n{kept}\n"));
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "CREATE TABLE amounts AS SELECT * FROM read_csv('{}')",
            path.display()
        ))
        .unwrap();
    engine
        .execute("CREATE TABLE copied AS SELECT amount FROM amounts")
        .unwrap();

    for table in ["amounts", "copied"] {
        let out = engine
            .execute(&format!("SELECT amount, ABS(amount) FROM {table} LIMIT 1"))
            .unwrap();
        assert_eq!(out.rows, vec![vec![Value::Int(-16), Value::Int(16)]]);

        let out = engine
            .execute(&format!("SELECT amount FROM {table} LIMIT 1 OFFSET 1"))
            .unwrap();
        assert_eq!(out.rows, vec![vec![Value::str(kept)]]);
    }
}

#[rstest]
#[case("1000000000000000100")]
#[case("9007199254740993")]
#[case("9223372036854775807")]
#[case("1152921504606846976")]
fn create_table_from_csv_keeps_large_integers_beside_decimals(#[case] large: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "amounts.csv", &format!("amount\n{large}\n0.5\n002\n"));
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "CREATE TABLE amounts AS SELECT * FROM read_csv('{}')",
            path.display()
        ))
        .unwrap();

    let out = engine
        .execute("SELECT amount, CAST(amount AS BIGINT) FROM amounts LIMIT 1")
        .unwrap();
    let large = Value::Int(large.parse().unwrap());
    assert_eq!(out.rows, vec![vec![large.clone(), large]]);

    let out = engine
        .execute("SELECT amount FROM amounts LIMIT 2 OFFSET 1")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Value::Float(0.5)], vec![Value::str("002")]]
    );
}

#[rstest]
#[case("16\n002")]
#[case("0.5\n002")]
#[case("16")]
fn appending_csv_keeps_leading_zeros(#[case] first: &str) {
    let dir = tempfile::tempdir().unwrap();
    let first = write_md(&dir, "first.csv", &format!("code\n{first}\n"));
    let second = write_md(&dir, "second.csv", "code\n003\n17\n");
    let db = dir.path().join("t.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store
        .execute_sql_mut(&format!(
            "CREATE TABLE codes AS SELECT * FROM read_csv('{}')",
            first.display()
        ))
        .unwrap();
    drop(store);

    // The policy has to survive reopening.
    let mut store = DocumentStore::open(&db).unwrap();
    store
        .execute_sql_mut(&format!(
            "INSERT INTO codes SELECT * FROM read_csv('{}')",
            second.display()
        ))
        .unwrap();
    let out = store
        .execute_sql_mut("SELECT code FROM codes WHERE code = '003' OR code = 17")
        .unwrap();

    assert_eq!(out.text_rows(), [["003"], ["17"]]);
}
