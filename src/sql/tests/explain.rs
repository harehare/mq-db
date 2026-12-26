use super::*;

// EXPLAIN / EXPLAIN ANALYZE

fn explain_detail(out: &QueryOutput, step: &str) -> String {
    out.text_rows()
        .into_iter()
        .find(|r| r[0] == step)
        .unwrap_or_else(|| panic!("no EXPLAIN row for step '{step}' in {:?}", out.text_rows()))[1]
        .clone()
}

#[test]
fn explain_reports_bitmap_index_for_block_type_eq() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.columns, vec!["step", "detail"]);
    assert!(explain_detail(&out, "query:where").contains("BitmapIndex"));
    assert!(explain_detail(&out, "query:zone-map").contains("not eligible"));
}

#[test]
fn explain_reports_zone_map_skip_eligibility() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE lang = 'rust'")
        .unwrap();
    assert!(explain_detail(&out, "query:zone-map").contains("eligible via lang"));
}

#[test]
fn explain_reports_full_scan_when_no_hint_applies() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE content LIKE '%foo%'")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("full scan"));
}

#[test]
fn explain_reports_multiple_candidates_with_costs() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nP1\n\nP2\n\nP3\n\nP4\n\n```rust\nfn main(){}\n```\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT * FROM blocks WHERE block_type = 'paragraph' AND lang = 'rust'")
        .unwrap();
    let detail = explain_detail(&out, "query:where");
    assert!(detail.contains("est."));
    assert!(detail.contains("also considered"));
    assert!(detail.contains("HashIndex(lang = 'rust') used"));
}

#[test]
fn explain_reports_no_where_row_when_no_where_clause() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("full scan"));
}

#[test]
fn explain_reports_hash_join_for_equi_join() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT h.content FROM blocks h
             JOIN blocks n ON n.document_id = h.document_id",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:join[0]").contains("hash join"));
}

#[test]
fn explain_reports_nested_loop_for_non_equi_join() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT h.content FROM blocks h
             JOIN blocks n ON n.pre > h.pre",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:join[0]").contains("nested loop"));
}

#[test]
fn explain_reports_group_by_order_by_and_limit() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT block_type, count(*) FROM blocks
             GROUP BY block_type ORDER BY block_type LIMIT 5",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:group-by").contains("1 key"));
    assert!(explain_detail(&out, "query:order-by").contains("ASC"));
    assert_eq!(explain_detail(&out, "query:limit"), "5");
}

#[test]
fn explain_describes_cte_separately_from_outer_query() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN WITH headings AS (SELECT content FROM blocks WHERE block_type = 'heading')
             SELECT content FROM headings",
        )
        .unwrap();
    assert!(explain_detail(&out, "cte:headings:where").contains("BitmapIndex"));
    assert!(explain_detail(&out, "query:from").contains("headings (cte)"));
}

#[test]
fn explain_analyze_runs_query_and_reports_row_count() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN ANALYZE SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(explain_detail(&out, "actual:rows"), "3 row(s) returned");
    assert!(explain_detail(&out, "actual:elapsed").contains("ms"));
    assert!(
        out.text_rows()
            .iter()
            .any(|r| r[1].contains("document(s) skipped by zone map"))
    );
}

#[test]
fn explain_analyze_skips_doc_stats_for_joins() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT h.content FROM blocks h
             JOIN blocks n ON n.document_id = h.document_id",
        )
        .unwrap();
    assert!(
        !out.text_rows()
            .iter()
            .any(|r| r[1].contains("document(s) skipped by zone map"))
    );
    assert!(explain_detail(&out, "actual:rows").contains("row(s) returned"));
}

#[test]
fn explain_rejects_non_select_statement() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("EXPLAIN CREATE TABLE notes (name TEXT)")
        .unwrap_err();
    assert!(err.to_string().contains("SELECT"));
}

#[test]
fn explain_under_write_back_delegates_correctly() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("EXPLAIN SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("BitmapIndex"));
}

#[rstest]
#[case::explain("EXPLAIN")]
#[case::analyze("EXPLAIN ANALYZE")]
fn explain_propagates_deadline_error_while_pricing(#[case] prefix: &str) {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store)
        .unwrap()
        .with_limits(crate::QueryLimits {
            deadline: Some(std::time::Instant::now()),
            max_intermediate_rows: None,
        });
    let err = engine
        .execute(&format!(
            "{prefix} SELECT content FROM blocks WHERE block_type = 'code' AND lang = 'rust'"
        ))
        .unwrap_err();
    assert!(err.to_string().contains("time limit"), "{err}");
}

fn analyze_rows(out: &QueryOutput, prefix: &str) -> Vec<String> {
    out.text_rows()
        .into_iter()
        .filter(|r| r[0].starts_with(prefix))
        .map(|r| r[1].clone())
        .collect()
}

#[test]
fn explain_analyze_reports_scan_rows_index_and_timing() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN ANALYZE SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let scan = analyze_rows(&out, "actual:scan");
    assert_eq!(scan.len(), 1, "{:?}", out.text_rows());
    assert!(scan[0].contains("BitmapIndex"), "{}", scan[0]);
    assert!(scan[0].contains("skipped by zone map"), "{}", scan[0]);
    assert!(scan[0].contains("time="), "{}", scan[0]);
    assert_eq!(analyze_rows(&out, "actual:select").len(), 1);
}

#[test]
fn explain_analyze_filter_reports_rows_in_and_out() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT b.content FROM blocks b
             JOIN blocks n ON n.document_id = b.document_id WHERE b.block_type = 'heading'",
        )
        .unwrap();
    let filter = analyze_rows(&out, "actual:filter");
    assert_eq!(filter.len(), 1, "{:?}", out.text_rows());
    assert!(filter[0].contains(" in"), "{}", filter[0]);
    assert!(!analyze_rows(&out, "actual:project").is_empty());
}

#[test]
fn plain_query_after_analyze_collects_nothing() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("EXPLAIN ANALYZE SELECT * FROM blocks")
        .unwrap();
    let out = engine.execute("EXPLAIN SELECT * FROM blocks").unwrap();
    assert!(analyze_rows(&out, "actual").is_empty());
}

#[test]
fn explain_analyze_limited_join_reports_one_scan() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT b.content FROM blocks b
             JOIN documents d ON d.id = b.document_id LIMIT 1",
        )
        .unwrap();
    let scans = analyze_rows(&out, "actual:scan");
    assert_eq!(scans.len(), 1, "{:?}", out.text_rows());
}

#[test]
fn explain_analyze_window_query_reports_project_rows() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT content, row_number() OVER (ORDER BY pre) FROM blocks LIMIT 2",
        )
        .unwrap();
    let project = analyze_rows(&out, "actual:project");
    assert_eq!(project.len(), 1, "{:?}", out.text_rows());
    assert!(project[0].starts_with("rows=2"), "{}", project[0]);
}

#[rstest::rstest]
#[case(
    "a.document_id = b.document_id AND b.pre = a.pre + 1",
    "hash join on a.document_id = b.document_id AND a.pre + 1 = b.pre"
)]
#[case("a.pre = a.post", "nested loop")]
#[case("a.pre + b.pre = 3", "nested loop")]
fn explain_names_every_hash_join_key(#[case] on: &str, #[case] expected: &str) {
    let store = make_store();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!(
            "EXPLAIN SELECT 1 FROM blocks a JOIN blocks b ON {on}"
        ))
        .unwrap();
    let detail = explain_detail(&out, "query:join[0]");

    assert!(detail.contains(expected), "{detail}");
}

#[rstest::rstest]
#[case(
    "RIGHT JOIN blocks b ON a.pre = b.pre",
    "hash join on a.pre = b.pre — full scan"
)]
#[case(
    "FULL JOIN blocks b ON a.pre = b.pre",
    "hash join on a.pre = b.pre — full scan"
)]
#[case("FULL JOIN blocks b ON a.pre < b.pre", "nested loop")]
#[case("JOIN blocks b USING (pre)", "hash join on a.pre = b.pre — full scan")]
#[case("NATURAL JOIN links b", "hash join on a.document_id = b.document_id")]
#[case("CROSS JOIN blocks b", "cross join — full scan")]
#[case(
    "JOIN blocks b ON a.pre = b.pre AND b.lang = 'rust'",
    "HashIndex(lang = 'rust'), filtered before the join"
)]
#[case("CROSS JOIN json_each(a.properties) b", "expanded for each left row")]
fn explain_describes_each_join_as_it_runs(#[case] join: &str, #[case] expected: &str) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let query = format!("SELECT count(*) FROM blocks a {join}");

    engine.execute(&query).unwrap();
    let out = engine.execute(&format!("EXPLAIN {query}")).unwrap();
    let detail = explain_detail(&out, "query:join[0]");

    assert!(detail.contains(expected), "{detail}");
}

#[test]
fn explain_finds_keys_through_an_earlier_using() {
    let store = make_store();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(
            "EXPLAIN SELECT 1 FROM blocks a JOIN blocks b USING (pre) JOIN blocks c USING (pre)",
        )
        .unwrap();
    let detail = explain_detail(&out, "query:join[1]");

    assert!(detail.contains("hash join on pre = c.pre"), "{detail}");
}
