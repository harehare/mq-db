use super::*;

#[test]
fn test_sql_documents_zone_map_columns() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT block_count, max_heading_depth, code_languages, frontmatter_keys \
             FROM documents",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "6".to_string(),
            "2".to_string(),
            "[\"rust\"]".to_string(),
            "[]".to_string(),
        ]]
    );
}

#[test]
fn test_sql_documents_properties_column() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: T\nowner: alice\nrank: 3\ntags: [a, b]\n---\n\n# H\n")
        .unwrap();
    store.add_str("# No frontmatter\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT properties FROM documents ORDER BY id")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec![
                "{\"owner\":\"alice\",\"rank\":3,\"tags\":[\"a\",\"b\"],\"title\":\"T\"}"
                    .to_string()
            ],
            vec!["{}".to_string()],
        ]
    );
    let out = engine
        .execute("SELECT title FROM documents WHERE json_extract(properties, 'owner') = 'alice'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["T".to_string()]]);
}

#[test]
fn test_sql_links_table() {
    let mut store = DocumentStore::new();
    store
        .add_str(
            "# T\n\nSee [docs](https://a.com/x \"tt\") and ![img](p.png) and [ref][r].\n\n\
             - item [l2](other.md#sec)\n\n> quote [q](q.md)\n\n[r]: https://r.com\n",
        )
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT kind, url, text, title FROM links ORDER BY block_id, kind")
        .unwrap();
    let row = |k: &str, u: &str, t: &str, ti: &str| {
        vec![k.to_string(), u.to_string(), t.to_string(), ti.to_string()]
    };
    assert_eq!(
        out.text_rows(),
        vec![
            row("image", "p.png", "img", ""),
            row("link", "https://a.com/x", "docs", "tt"),
            row("ref", "r", "ref", ""),
            row("link", "other.md#sec", "l2", ""),
            row("link", "q.md", "q", ""),
        ]
    );
    // The first three are in one paragraph, so one block.
    let out = engine
        .execute("SELECT count(DISTINCT block_id) FROM links WHERE kind IN ('link', 'image', 'ref') AND url NOT LIKE '%.md%'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1"]]);
}

#[test]
fn test_sql_links_join_blocks() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n[x](x.md)\n").unwrap();
    store.add_str("# B\n\nplain\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT b.content FROM links l JOIN blocks b \
             ON b.document_id = l.document_id AND b.id = l.block_id",
        )
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
}

#[rstest::rstest]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "a", "x")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "$.n", "3")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "f", "1.5")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "b", "true")]
#[case(r#"{"a":{"b":{"c":"deep"}}}"#, "$.a.b.c", "deep")]
#[case(r#"{"tags":["x","y"]}"#, "tags[1]", "y")]
#[case(r#"{"tags":["x","y"]}"#, "$.tags", r#"["x","y"]"#)]
#[case(r#"{"a":"say \"hi\", ok"}"#, "a", r#"say "hi", ok"#)]
#[case(r#"{"a":"x"}"#, "b", "NULL")]
#[case(r#"{"a":"x"}"#, "a.b", "NULL")]
#[case(r#"{"tags":["x"]}"#, "tags[5]", "NULL")]
#[case("not json", "a", "NULL")]
fn test_sql_json_extract(#[case] json: &str, #[case] path: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let json = json.replace('\'', "\'\'");
    let out = engine
        .execute(&format!("SELECT json_extract('{json}', '{path}')"))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], expected);
}

#[rstest::rstest]
#[case(r#"'{"a":"x","n":3}'->>'a'"#, "x")]
#[case(r#"'{"a":"x","n":3}'->'a'"#, r#""x""#)]
#[case(r#"'{"a":"x","n":3}'->>'n'"#, "3")]
#[case(r#"'{"a":{"b":[10,20]}}'->'a'->'b'->>1"#, "20")]
#[case(r#"'{"a":{"b":{"c":"deep"}}}'->'a'->'b'->>'c'"#, "deep")]
#[case(r#"'{"tags":["x","y"]}'->'tags'"#, r#"["x","y"]"#)]
#[case(r#"'{"a":"x"}'->>'missing'"#, "NULL")]
#[case(r#"'[1,2]'->>5"#, "NULL")]
#[case("'not json'->>'a'", "NULL")]
#[case(r#"CAST('{"n":"42"}'->>'n' AS INTEGER) + 1"#, "43")]
#[case("CAST('3.9' AS INTEGER)", "3")]
#[case("CAST('abc' AS INTEGER)", "NULL")]
#[case("CAST(2 AS FLOAT)", "2")]
#[case("CAST(7 AS TEXT)", "7")]
#[case("CAST('true' AS BOOLEAN)", "true")]
#[case("CAST(NULL AS INTEGER)", "NULL")]
#[case("CAST('18446744073709551615' AS INTEGER)", "NULL")]
#[case("CAST('9223372036854775807' AS INTEGER)", "9223372036854775807")]
#[case("CAST('-9223372036854775808' AS INTEGER)", "-9223372036854775808")]
#[case("CAST('-9223372036854775809' AS INTEGER)", "NULL")]
#[case("CAST('1e30' AS INTEGER)", "NULL")]
#[case("CAST('-3.9' AS INTEGER)", "-3")]
#[case("CAST('18446744073709551616' AS FLOAT)", "18446744073709552000")]
#[case("'18446744073709551616' / 2", "9223372036854776000")]
#[case("'18446744073709551616' + 0", "18446744073709552000")]
fn test_sql_json_arrow_and_cast(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(&format!("SELECT {expr}")).unwrap();
    assert_eq!(out.text_rows()[0][0], expected);
}

#[test]
fn test_sql_properties_arrow_filter() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: A\nrank: 3\n---\n\n# A\n")
        .unwrap();
    store
        .add_str("---\ntitle: B\nrank: 1\n---\n\n# B\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT properties->>'title' FROM documents WHERE properties->>'rank' > 2")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["A".to_string()]]);
}

#[test]
fn test_sql_properties_json_escapes_control_characters() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: \"a\\nb\\tc \\\"q\\\"\"\n---\n\n# H\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT json_extract(properties, 'title') FROM documents")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "a\nb\tc \"q\"");
}

#[test]
fn test_sql_json_output_escapes_control_characters() {
    let mut store = DocumentStore::new();
    store.add_str("# H\n\n```\na\tb\n```\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'code'")
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&out.to_json()).unwrap();
    assert_eq!(parsed[0]["content"], "a\tb");
}

#[rstest::rstest]
#[case("cosine_similarity('[1,0]', '[1,0]')", "1")]
#[case("cosine_similarity('[1,0]', '[0,1]')", "0")]
#[case("cosine_similarity('[3,4]', '[3,4]')", "1")]
#[case("dot_product('[1,2,3]', '[4,5,6]')", "32")]
#[case("l2_distance('[0,0]', '[3,4]')", "5")]
#[case("COSINE_SIMILARITY('[1,0]', '[1,0]')", "1")]
#[case("cosine_similarity('[1,0]', '[1,0,0]')", "NULL")]
#[case("cosine_similarity('[0,0]', '[1,0]')", "NULL")]
#[case("cosine_similarity('[]', '[]')", "NULL")]
#[case("cosine_similarity('[1,\"a\"]', '[1,0]')", "NULL")]
#[case("cosine_similarity('not json', '[1,0]')", "NULL")]
#[case("dot_product('[+1,02]', '[3,4]')", "NULL")]
#[case("dot_product('[.5,1.]', '[3,4]')", "NULL")]
#[case("dot_product('[1,2,]', '[3,4]')", "NULL")]
#[case("cosine_similarity(NULL, '[1,0]')", "NULL")]
fn test_sql_vector_functions(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(&format!("SELECT {expr}")).unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[test]
fn test_sql_nearest_by_embedding() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (name TEXT, embedding TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO emb VALUES ('x', '[1,0]'), ('y', '[0,1]'), ('xy', '[0.7,0.7]')")
        .unwrap();
    let out = engine
        .execute(
            "SELECT name FROM emb \
             ORDER BY cosine_similarity(embedding, '[0.1,1]') DESC LIMIT 2",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["y".to_string()], vec!["xy".to_string()]]
    );
}

#[test]
fn test_sql_embeddings_keyed_by_content_hash() {
    let hash_of = |md: &str, content: &str| {
        let mut store = DocumentStore::new();
        store.add_str(md).unwrap();
        let engine = SqlEngine::new(&store).unwrap();
        engine
            .execute(&format!(
                "SELECT content_hash FROM blocks WHERE content = '{content}'"
            ))
            .unwrap()
            .text_rows()[0][0]
            .clone()
    };
    let alpha = hash_of("# One\n\nalpha\n", "alpha");

    // `alpha` moved behind new content; `beta` has no embedding yet.
    let mut store = DocumentStore::new();
    store
        .add_str("# New\n\nintro\n\n# One\n\nalpha\n\n# Two\n\nbeta\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (content_hash TEXT, embedding TEXT)")
        .unwrap();
    engine
        .execute(&format!("INSERT INTO emb VALUES ('{alpha}', '[1,0]')"))
        .unwrap();

    let found = engine
        .execute(
            "SELECT b.content FROM emb e JOIN blocks b ON b.content_hash = e.content_hash \
             ORDER BY cosine_similarity(e.embedding, '[1,0]') DESC",
        )
        .unwrap();
    assert_eq!(found.text_rows(), vec![vec!["alpha".to_string()]]);

    let missing = engine
        .execute(
            "SELECT b.content FROM blocks b \
             LEFT JOIN emb e ON b.content_hash = e.content_hash \
             WHERE b.block_type = 'paragraph' AND e.content_hash IS NULL ORDER BY b.pre",
        )
        .unwrap();
    assert_eq!(
        missing.text_rows(),
        vec![vec!["intro".to_string()], vec!["beta".to_string()]]
    );
}

fn anchors_of(md: &str) -> Vec<(String, String)> {
    let mut store = DocumentStore::new();
    store.add_str(md).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("SELECT content, anchor FROM blocks ORDER BY pre")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect()
}

#[test]
fn test_sql_block_anchor_paths() {
    let got = anchors_of(
        "intro\n\n# Guide\n\ntext\n\n## Install\n\na\n\n```sh\nx\n```\n\n## Install\n\nb\n\n# Guide\n\nc\n",
    );
    let anchors: Vec<&str> = got.iter().map(|(_, a)| a.as_str()).collect();
    assert_eq!(
        anchors,
        vec![
            "::paragraph:1",
            "guide",
            "guide::paragraph:1",
            "guide/install",
            "guide/install::paragraph:1",
            "guide/install::code:1",
            "guide/install-2",
            "guide/install-2::paragraph:1",
            "guide-2",
            "guide-2::paragraph:1",
        ]
    );
}

#[test]
fn test_sql_block_anchor_survives_unrelated_edits() {
    let before = anchors_of("# A\n\none\n\n# B\n\ntwo\n");
    let after = anchors_of("# New\n\nx\n\n# A\n\none\n\nmore\n\n# B\n\ntwo\n");
    let find = |v: &[(String, String)], c: &str| v.iter().find(|(x, _)| x == c).unwrap().1.clone();
    assert_eq!(find(&before, "two"), find(&after, "two"));
    assert_eq!(find(&before, "one"), find(&after, "one"));
}

#[test]
fn test_sql_content_hash_depends_on_type_and_content_only() {
    let mut store = DocumentStore::new();
    store
        .add_str("# A\n\nsame\n\n# B\n\nsame\n\nother\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine
        .execute(
            "SELECT content, content_hash FROM blocks WHERE block_type = 'paragraph' ORDER BY pre",
        )
        .unwrap()
        .text_rows();
    assert_eq!(rows[0][1], rows[1][1]);
    assert_ne!(rows[0][1], rows[2][1]);
    // SHA-256 of "paragraph\0same"; a change here invalidates stored keys.
    assert_eq!(
        rows[0][1],
        "01d3ea3eebc4f7fbc779042206127485e0a9d81e8d4ca3efca038f1fda5ab3c1"
    );
}

#[test]
fn test_sql_distinct_content_hash() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nsame\n\n# B\n\nsame\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT DISTINCT content_hash, content FROM blocks WHERE block_type = 'paragraph'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
}

#[test]
fn json_output_uses_value_types_not_text_shape() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT '007' AS code, 7 AS n, NULL AS z, 'true' AS t")
        .unwrap();
    assert_eq!(
        out.to_json(),
        "[{\"code\":\"007\",\"n\":7,\"z\":null,\"t\":\"true\"}]\n"
    );
    assert_eq!(
        out.to_json_value(),
        serde_json::json!([{"code": "007", "n": 7, "z": null, "t": "true"}])
    );
}

#[test]
fn test_sql_content_equality_matches_a_full_scan() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Title\n\nSame Text\n\nsame text\n\n日本語の段落\n\nÄrger\n")
        .unwrap();
    store
        .add_str("# Other\n\nSAME TEXT\n\nunrelated\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for needle in [
        "same text",
        "SAME TEXT",
        "日本語の段落",
        "ärger",
        "absent",
        "",
    ] {
        let indexed = engine
            .execute(&format!(
                "SELECT document_id, pre FROM blocks WHERE content = '{needle}' ORDER BY document_id, pre"
            ))
            .unwrap()
            .text_rows();
        let scanned = engine
            .execute(&format!(
                "SELECT document_id, pre FROM blocks WHERE content || '' = '{needle}' ORDER BY document_id, pre"
            ))
            .unwrap()
            .text_rows();
        assert_eq!(indexed, scanned, "needle {needle:?}");
    }
}
