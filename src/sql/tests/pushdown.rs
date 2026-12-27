use super::*;

// Join predicate pushdown. Queries over real tables are compared with the same
// query over CTE copies, which are never pre-filtered.

const MD_A: &str = "---\ntags: [t]\n---\n# A\n\nalpha\n\n```rust\nfn a() {}\n```\n\n[x](u1)\n";
const MD_B: &str = "# B\n\n## B2\n\nbeta\n\n```go\nfunc b() {}\n```\n\n[y](u2)\n";

fn fixture() -> DocumentStore {
    let mut store = DocumentStore::new();
    store.add_str(MD_A).unwrap();
    store.add_str(MD_B).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE l (id INTEGER, k TEXT, v TEXT, n INTEGER)",
        "CREATE TABLE r (id INTEGER, k TEXT, w TEXT, n INTEGER)",
        "CREATE TABLE s (k TEXT, z TEXT)",
        "INSERT INTO l VALUES (1,'1','a',10), (2,'2','b',20), (3,'3','c',NULL), \
         (4,NULL,'d',40), (5,'2',NULL,50)",
        "INSERT INTO r VALUES (1,'1','x',10), (2,'2','y',NULL), (3,'2','z',30), \
         (4,'9','q',90), (5,NULL,'n',50)",
        "INSERT INTO s VALUES ('1','p'), ('2','q'), ('2','r'), (NULL,'s')",
    ] {
        engine.execute(sql).unwrap();
    }
    store
}

const NAMES: [(&str, &str); 8] = [
    ("{b}", "blocks"),
    ("{d}", "documents"),
    ("{k}", "links"),
    ("{l}", "l"),
    ("{r}", "r"),
    ("{s}", "s"),
    ("{b2}", "blocks"),
    ("{l2}", "l"),
];

fn real(sql: &str) -> String {
    NAMES
        .iter()
        .fold(sql.to_string(), |s, (p, n)| s.replace(p, n))
}

fn copies(sql: &str) -> String {
    let mut body = sql.to_string();
    for (p, n) in [
        ("{b2}", "cb2"),
        ("{l2}", "cl2"),
        ("{b}", "cb"),
        ("{d}", "cd"),
        ("{k}", "ck"),
        ("{l}", "cl"),
        ("{r}", "cr"),
        ("{s}", "cs"),
    ] {
        body = body.replace(p, n);
    }
    format!(
        "WITH cb AS (SELECT * FROM blocks), cb2 AS (SELECT * FROM blocks), \
         cd AS (SELECT * FROM documents), ck AS (SELECT * FROM links), \
         cl AS (SELECT * FROM l), cl2 AS (SELECT * FROM l), \
         cr AS (SELECT * FROM r), cs AS (SELECT * FROM s) {body}"
    )
}

fn sorted(out: &QueryOutput) -> Vec<String> {
    let mut rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
    rows.sort();
    rows
}

/// Runs `sql` both ways and returns the row count. `ordered` also compares
/// row order, otherwise rows are compared as a multiset.
fn check(store: &DocumentStore, sql: &str, ordered: bool) -> usize {
    let engine = SqlEngine::new(store).unwrap();
    let got = engine
        .execute(&real(sql))
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let want = engine
        .execute(&copies(sql))
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(got.columns, want.columns, "{sql}");

    if ordered {
        assert_eq!(got.rows, want.rows, "{sql}");
    } else {
        assert_eq!(sorted(&got), sorted(&want), "{sql}");
    }
    got.rows.len()
}

/// What EXPLAIN reports as pushed, e.g. `["a: a.v = 'b' (full scan)"]`.
fn pushed(store: &DocumentStore, sql: &str) -> Vec<String> {
    let out = SqlEngine::new(store)
        .unwrap()
        .execute(&format!("EXPLAIN {}", real(sql)))
        .unwrap();
    out.text_rows()
        .into_iter()
        .filter(|r| r[0].ends_with(":pushdown"))
        .map(|r| r[1].clone())
        .collect()
}

#[rstest]
// Plain comparisons on each side
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 AND b.n <= 30")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n >= 20 AND b.n < 90")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v <> 'a' AND b.w != 'x'")]
// Several conjuncts for one table, and a cross-table conjunct left behind
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 AND a.n < 50 AND b.w <> 'y'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 AND a.id = b.id")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n = b.n AND a.v = 'a'")]
// Unqualified names, with and without a clash
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE v = 'b'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE w = 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE k = '2' AND w <> 'y'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE id = 3")]
// Table name used as the qualifier, no alias
#[case("SELECT * FROM {l} l JOIN {r} r ON l.k = r.k WHERE l.v = 'b' AND r.w = 'z'")]
// Case-insensitive qualifier and keyword spelling
#[case("SELECT * FROM {l} A JOIN {r} B ON a.k = b.k WHERE A.V = 'b' AND B.W = 'z'")]
// NULL handling: IS [NOT] NULL, NOT, three-valued logic
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n IS NULL")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n IS NOT NULL AND b.n IS NULL")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE NOT (a.n = 20)")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE NOT (a.v = 'a') AND NOT b.n = 10")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n <> 10")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.k = b.k AND a.v IS NULL")]
// OR, IN, BETWEEN, LIKE, ILIKE and their negations
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' OR a.v = 'a'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE (a.v = 'b' OR a.n = 10) AND b.w <> 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' OR b.w = 'x'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.k IN ('2', '3') AND b.w IN ('y', 'q')")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.k NOT IN ('2')")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n IN (10, 20, NULL)")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n BETWEEN 10 AND 20")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.n NOT BETWEEN 10 AND 20")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w LIKE 'x%' OR b.w LIKE '_'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w NOT LIKE 'x%'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v ILIKE 'B'")]
// Expressions that cannot be pushed, mixed with ones that can
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n + 10 = 30 AND b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE upper(a.v) = 'B' AND b.w = 'y'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE length(b.w) = 1 AND a.n = 20")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' AND b.n IN (SELECT n FROM r)")]
#[case(
    "SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE EXISTS (SELECT 1 FROM s WHERE s.k = a.k)"
)]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = (SELECT max(v) FROM l)")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE 1 = 1")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE 1 = 0 AND a.v = 'a'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE true AND a.v = 'a'")]
// Nothing survives
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'none'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'none'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'a' AND b.w = 'z'")]
fn inner_join_matches_unpushed(#[case] sql: &str) {
    check(&fixture(), sql, false);
}

#[rstest]
// A filter on the preserved (left) side may be pushed
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.n IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.k IN ('2', '3')")]
#[case("SELECT * FROM {l} a LEFT OUTER JOIN {r} b ON a.k = b.k WHERE a.n > 10")]
// A filter on the NULL-extended side must not be pushed
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w = 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w <> 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE NOT (b.w = 'z')")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.n IS NOT NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w IS NULL OR b.w = 'x'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE w IS NULL")]
// Both sides
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.n >= 20 AND b.w IS NULL")]
// A predicate in ON stays part of the join
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'z' WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND a.n > 10")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND b.w = 'z' WHERE a.n > 10")]
// Chains
#[case(
    "SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k LEFT JOIN {s} c ON b.k = c.k \
     WHERE a.v = 'b' AND c.z = 'r'"
)]
#[case(
    "SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k LEFT JOIN {s} c ON b.k = c.k \
     WHERE c.z IS NULL"
)]
#[case(
    "SELECT * FROM {l} a JOIN {r} b ON a.k = b.k LEFT JOIN {s} c ON b.k = c.k \
     WHERE b.w = 'z' AND a.n > 10"
)]
#[case(
    "SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k JOIN {s} c ON b.k = c.k \
     WHERE a.n > 10 AND c.z <> 'q'"
)]
fn left_join_matches_unpushed(#[case] sql: &str) {
    check(&fixture(), sql, false);
}

#[rstest]
// Join kinds the planner leaves alone
#[case("SELECT * FROM {l} a RIGHT JOIN {r} b ON a.k = b.k WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a RIGHT JOIN {r} b ON a.k = b.k WHERE b.w = 'z'")]
#[case("SELECT * FROM {l} a FULL JOIN {r} b ON a.k = b.k WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a FULL JOIN {r} b ON a.k = b.k WHERE a.v IS NULL")]
#[case("SELECT * FROM {l} a JOIN {r} b USING (k) WHERE a.v = 'b'")]
#[case("SELECT * FROM {l} a NATURAL JOIN {s} WHERE a.v = 'b'")]
// Cross and comma joins
#[case("SELECT * FROM {l} a CROSS JOIN {s} c WHERE a.v = 'b' AND c.z = 'q'")]
#[case("SELECT * FROM {l} a, {r} b WHERE a.k = b.k AND a.v = 'b' AND b.w = 'z'")]
#[case("SELECT * FROM {l} a, {r} b WHERE a.v = 'b'")]
#[case(
    "SELECT * FROM {l} a, {r} b, {s} c WHERE a.k = b.k AND b.k = c.k AND c.z = 'r' AND a.n > 10"
)]
#[case("SELECT * FROM {l} a, {r} b, {s} c WHERE a.v = 'zzz'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k, {s} c WHERE c.z = 'q' AND a.v = 'b'")]
// Self joins keep each alias separate
#[case("SELECT * FROM {l} a JOIN {l2} b ON a.k = b.k WHERE a.id = 2 AND b.id = 5")]
#[case("SELECT * FROM {l} a JOIN {l2} b ON a.k = b.k WHERE a.id < b.id AND a.v = 'b'")]
#[case("SELECT * FROM {l} a JOIN {l2} b ON a.id = b.id WHERE a.n = 20 OR a.n = 10")]
#[case("SELECT * FROM {l} a LEFT JOIN {l2} b ON a.k = b.k WHERE b.id IS NULL")]
// Duplicate aliases are not planned
#[case("SELECT * FROM {l} a, {r} a WHERE a.v = 'b'")]
// Derived tables, UNNEST, table functions and CTEs are not pre-filtered
#[case("SELECT * FROM (SELECT * FROM l) a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN (SELECT * FROM r) b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN unnest('[1, 2]') AS u(x) ON a.id = u.x WHERE a.v = 'b'")]
fn other_join_shapes_match_unpushed(#[case] sql: &str) {
    check(&fixture(), sql, false);
}

#[rstest]
#[case("SELECT a.v, count(*) FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w <> 'q' GROUP BY a.v")]
#[case(
    "SELECT a.k, count(*) c FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 0 \
     GROUP BY a.k HAVING count(*) > 1"
)]
#[case("SELECT count(*) FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'none'")]
#[case("SELECT count(*), max(b.n), min(a.n) FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10")]
#[case("SELECT DISTINCT a.k FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w <> 'x'")]
#[case(
    "SELECT a.id, b.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 ORDER BY b.id DESC, a.id"
)]
#[case(
    "SELECT a.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w <> 'q' ORDER BY a.id LIMIT 2 OFFSET 1"
)]
#[case("SELECT a.id, b.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 ORDER BY 1, 2 LIMIT 1")]
#[case(
    "SELECT a.id, row_number() OVER (PARTITION BY a.k ORDER BY b.id) rn \
     FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 ORDER BY a.id, rn"
)]
#[case(
    "SELECT a.id, b.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 \
     QUALIFY row_number() OVER (PARTITION BY a.k ORDER BY b.id) = 1 ORDER BY a.id"
)]
#[case(
    "SELECT a.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 \
     UNION ALL SELECT a.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'z' ORDER BY 1"
)]
#[case(
    "SELECT * FROM (SELECT a.id, b.w FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10) t \
     WHERE t.w <> 'z' ORDER BY id, w"
)]
#[case(
    "SELECT a.id FROM {l} a WHERE a.k IN (SELECT b.k FROM {r} b JOIN {s} c ON b.k = c.k WHERE c.z = 'r')"
)]
#[case(
    "SELECT a.id, (SELECT count(*) FROM {r} b JOIN {s} c ON b.k = c.k WHERE c.z = 'r' AND b.k = a.k) AS cnt \
     FROM {l} a ORDER BY a.id"
)]
fn clauses_around_a_pushed_join_match_unpushed(#[case] sql: &str) {
    let ordered = sql.contains("ORDER BY");
    check(&fixture(), sql, ordered);
}

#[test]
fn nothing_matching_still_returns_the_declared_columns() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none'")
        .unwrap();
    assert!(out.rows.is_empty());
    assert_eq!(out.columns.len(), 8);
    let out = engine
        .execute("SELECT b.w, a.v FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none'")
        .unwrap();
    assert!(out.rows.is_empty());
    assert_eq!(out.columns, vec!["w".to_string(), "v".to_string()]);
}

#[rstest]
#[case("SELECT nope FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none'")]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'none' AND b.nope = 1")]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.nope = 1")]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE nope = 1 AND a.v = 'a'")]
fn unknown_columns_still_fail_when_nothing_survives(#[case] sql: &str) {
    let store = fixture();
    let error = SqlEngine::new(&store).unwrap().execute(sql).unwrap_err();
    assert!(error.to_string().contains("unknown column"), "{error}");
}

#[rstest]
// blocks, documents and links in every position
#[case(
    "SELECT d.id, b.content FROM {b} b JOIN {d} d ON d.id = b.document_id \
     WHERE b.block_type = 'code' AND b.lang = 'rust'"
)]
#[case(
    "SELECT b.content FROM {d} d JOIN {b} b ON b.document_id = d.id \
     WHERE d.id = 1 AND depth = 1"
)]
#[case(
    "SELECT b.content FROM {d} d JOIN {b} b ON b.document_id = d.id \
     WHERE d.title = 'A' AND b.block_type = 'paragraph'"
)]
#[case(
    "SELECT d.path, b.content FROM {d} d JOIN {b} b ON b.document_id = d.id \
     WHERE d.block_count > 3 AND b.block_type IN ('heading', 'code')"
)]
#[case(
    "SELECT k.url, b.content FROM {k} k JOIN {b} b ON b.id = k.block_id \
     WHERE k.url = 'u1' AND b.block_type = 'paragraph'"
)]
#[case(
    "SELECT k.url, b.content FROM {k} k JOIN {b} b ON b.id = k.block_id \
     WHERE k.kind = 'link' AND k.url LIKE 'u%' AND b.depth <> 1"
)]
#[case("SELECT d.id, k.url FROM {d} d JOIN {k} k ON k.document_id = d.id WHERE k.url = 'u2'")]
#[case(
    "SELECT b.id, k.url FROM {b} b LEFT JOIN {k} k ON k.block_id = b.id \
     WHERE b.block_type = 'paragraph' AND k.url IS NULL"
)]
#[case(
    "SELECT b.id, k.url FROM {b} b LEFT JOIN {k} k ON k.block_id = b.id \
     WHERE b.block_type = 'paragraph'"
)]
#[case(
    "SELECT b.content, d.title, k.url FROM {b} b JOIN {d} d ON d.id = b.document_id \
     JOIN {k} k ON k.block_id = b.id WHERE d.id = 0 AND b.block_type = 'paragraph'"
)]
// Self join on blocks: each alias is filtered separately
#[case(
    "SELECT h.content, c.content FROM {b} h JOIN {b2} c ON c.document_id = h.document_id \
     WHERE h.block_type = 'heading' AND c.block_type = 'code'"
)]
#[case(
    "SELECT h.content, c.content FROM {b} h JOIN {b2} c ON c.document_id = h.document_id \
     WHERE h.lang = '' AND c.lang = 'go'"
)]
#[case(
    "SELECT h.content, c.content FROM {b} h JOIN {b2} c ON c.document_id = h.document_id \
     WHERE h.block_type = 'heading' OR c.block_type = 'code'"
)]
// Custom table against blocks
#[case(
    "SELECT b.content, l.v FROM {b} b JOIN {l} l ON l.id = b.document_id \
     WHERE b.block_type = 'code' AND l.v = 'a'"
)]
#[case("SELECT b.content, l.v FROM {b} b, {l} l WHERE b.block_type = 'code' AND l.id < 3")]
fn builtin_tables_match_unpushed(#[case] sql: &str) {
    let store = fixture();
    // The CTE copies of builtin tables must not change the answer.
    let n = check(&store, sql, false);
    let _ = n;
}

#[test]
fn builtin_filters_return_the_expected_rows() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
             WHERE b.block_type = 'code' AND d.title = 'B'",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["func b() {}".to_string()]]);
}

#[rstest]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' LIMIT 1")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'z' LIMIT 1")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z' LIMIT 5")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'none' LIMIT 5")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'none' LIMIT 5")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 LIMIT 2 OFFSET 1")]
#[case("SELECT a.v FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 LIMIT 0")]
#[case("SELECT a.v FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 LIMIT 100")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.n > 10 LIMIT 2")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE b.w IS NULL LIMIT 2")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.k = '2' AND b.w = 'z' LIMIT 1")]
#[case(
    "SELECT * FROM {l} a JOIN {r} b ON a.k = b.k JOIN {s} c ON b.k = c.k WHERE c.z = 'r' LIMIT 3"
)]
#[case(
    "SELECT * FROM {l} a JOIN {r} b ON a.k = b.k JOIN {s} c ON b.k = c.k \
     WHERE a.n > 10 AND b.w <> 'y' AND c.z = 'q' LIMIT 3"
)]
fn limited_joins_match_unpushed(#[case] sql: &str) {
    // No ORDER BY: only which rows are chosen may differ between plans, so
    // check the count and that every row is one the full result contains.
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let got = engine.execute(&real(sql)).unwrap();
    let want = engine.execute(&copies(sql)).unwrap();
    assert_eq!(got.columns, want.columns, "{sql}");
    assert_eq!(got.rows.len(), want.rows.len(), "{sql}");
    let unlimited = sql
        .split(" LIMIT")
        .next()
        .map(str::to_string)
        .unwrap_or_default();
    let all = sorted(&engine.execute(&copies(&unlimited)).unwrap());

    for row in sorted(&got) {
        assert!(all.contains(&row), "{sql}: {row} not in the full result");
    }
}

/// Enough rows that the limited join stops well before the end of the scan.
fn big_fixture() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE l (id INTEGER, k TEXT, v TEXT, n INTEGER)")
        .unwrap();
    engine
        .execute("CREATE TABLE r (id INTEGER, k TEXT, w TEXT, n INTEGER)")
        .unwrap();
    engine.execute("CREATE TABLE s (k TEXT, z TEXT)").unwrap();
    let l: Vec<String> = (0..300)
        .map(|i| format!("({i}, '{}', 'v{}', {})", i % 20, i % 7, i))
        .collect();
    let r: Vec<String> = (0..120)
        .map(|i| format!("({i}, '{}', 'w{}', {})", i % 25, i % 5, i * 2))
        .collect();
    engine
        .execute(&format!("INSERT INTO l VALUES {}", l.join(",")))
        .unwrap();
    engine
        .execute(&format!("INSERT INTO r VALUES {}", r.join(",")))
        .unwrap();
    store
}

#[rstest]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v = 'v3' AND b.w = 'w2'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n >= 250 AND b.n < 40")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v IN ('v1', 'v2') OR a.n = 7")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.n < 30 AND b.w IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.v = 'v0'")]
#[case(
    "SELECT a.id, b.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE b.w = 'w1' ORDER BY a.id, b.id LIMIT 7"
)]
fn larger_tables_match_unpushed(#[case] sql: &str) {
    let ordered = sql.contains("ORDER BY");
    let n = check(&big_fixture(), sql, ordered);
    assert!(
        n > 0 || sql.contains("b.w IS NULL"),
        "{sql} matched nothing"
    );
}

#[test]
fn limit_over_a_filtered_join_gets_enough_rows() {
    let store = big_fixture();
    let engine = SqlEngine::new(&store).unwrap();

    for (limit, offset) in [(1, 0), (5, 0), (5, 3), (50, 0), (1000, 0), (3, 1000)] {
        let sql = format!(
            "SELECT a.id, b.id FROM l a JOIN r b ON a.k = b.k \
             WHERE a.v = 'v3' AND b.w = 'w2' LIMIT {limit} OFFSET {offset}"
        );
        let full = engine
            .execute(
                "SELECT a.id, b.id FROM l a JOIN r b ON a.k = b.k \
                 WHERE a.v = 'v3' AND b.w = 'w2'",
            )
            .unwrap()
            .rows
            .len();
        let got = engine.execute(&sql).unwrap().rows.len();
        assert_eq!(got, full.saturating_sub(offset).min(limit), "{sql}");
    }
}

#[test]
fn pushed_filters_see_data_changes() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT b.w FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b' ORDER BY b.w";
    assert_eq!(engine.execute(sql).unwrap().rows.len(), 2);
    engine
        .execute("UPDATE l SET v = 'zz' WHERE id = 2")
        .unwrap();
    assert_eq!(engine.execute(sql).unwrap().rows.len(), 0);
    engine
        .execute("INSERT INTO l VALUES (9, '1', 'b', 1)")
        .unwrap();
    assert_eq!(engine.execute(sql).unwrap().rows.len(), 1);
    engine.execute("DELETE FROM r WHERE w = 'x'").unwrap();
    assert_eq!(engine.execute(sql).unwrap().rows.len(), 0);
}

#[test]
fn pushdown_works_inside_dml_and_ctas() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(
            "CREATE TABLE joined AS SELECT a.id AS aid, b.id AS bid FROM l a \
             JOIN r b ON a.k = b.k WHERE a.n > 10 AND b.w <> 'y'",
        )
        .unwrap();
    let want = engine
        .execute(&copies(
            "SELECT a.id, b.id FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n > 10 AND b.w <> 'y'",
        ))
        .unwrap();
    let got = engine.execute("SELECT aid, bid FROM joined").unwrap();
    assert_eq!(sorted(&got), sorted(&want));
    engine
        .execute(
            "INSERT INTO joined SELECT a.id, b.id FROM l a JOIN r b ON a.k = b.k \
             WHERE a.v = 'a' AND b.w = 'x'",
        )
        .unwrap();
    assert_eq!(
        engine.execute("SELECT * FROM joined").unwrap().rows.len(),
        want.rows.len() + 1
    );
}

#[rstest]
#[case(
    "SELECT * FROM lv a JOIN r b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'",
    "SELECT * FROM (SELECT * FROM l WHERE n > 10) a JOIN r b ON a.k = b.k \
     WHERE a.v = 'b' AND b.w = 'z'"
)]
#[case(
    "SELECT * FROM l a JOIN lv b ON a.k = b.k WHERE a.v = 'b' AND b.n = 50",
    "SELECT * FROM l a JOIN (SELECT * FROM l WHERE n > 10) b ON a.k = b.k \
     WHERE a.v = 'b' AND b.n = 50"
)]
#[case(
    "WITH c AS (SELECT * FROM l WHERE n > 10) \
     SELECT * FROM l a JOIN c b ON a.k = b.k WHERE a.v = 'b' AND b.n = 50",
    "SELECT * FROM l a JOIN (SELECT * FROM l WHERE n > 10) b ON a.k = b.k \
     WHERE a.v = 'b' AND b.n = 50"
)]
// A CTE shadows the real table of the same name.
#[case(
    "WITH l AS (SELECT 2 AS id, '2' AS k, 'b' AS v, 1 AS n) \
     SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b'",
    "SELECT * FROM (SELECT 2 AS id, '2' AS k, 'b' AS v, 1 AS n) a JOIN r b ON a.k = b.k \
     WHERE a.v = 'b'"
)]
fn views_and_ctes_are_not_prefiltered(#[case] sql: &str, #[case] reference: &str) {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW lv AS SELECT * FROM l WHERE n > 10")
        .unwrap();
    assert!(
        pushed(&store, sql).is_empty() || sql.contains("JOIN r b") && sql.starts_with("WITH l")
    );
    let got = engine.execute(sql).unwrap();
    let want = engine.execute(reference).unwrap();
    assert_eq!(got.columns, want.columns, "{sql}");
    assert_eq!(sorted(&got), sorted(&want), "{sql}");
    assert!(!got.rows.is_empty(), "{sql}");
}

#[rstest]
// What is pushed, per table.
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b'",
    &["a: a.v = 'b' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'",
    &["a: a.v = 'b' (full scan)", "b: b.w = 'z' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n > 10 AND b.w = 'z' AND a.n < 50",
    &["a: a.n > 10 AND a.n < 50 (full scan)", "b: b.w = 'z' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b' OR a.n = 10",
    &["a: a.v = 'b' OR a.n = 10 (full scan)"]
)]
// Not pushed: spans tables, NULL-extended side, non-pure, no filter.
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = b.w", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b' OR b.w = 'x'", &[])]
#[case("SELECT * FROM l a LEFT JOIN r b ON a.k = b.k WHERE b.w = 'z'", &[])]
#[case("SELECT * FROM l a LEFT JOIN r b ON a.k = b.k WHERE b.w IS NULL", &[])]
#[case(
    "SELECT * FROM l a LEFT JOIN r b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'",
    &["a: a.v = 'b' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE upper(a.v) = 'B'",
    &["a: upper(a.v) = 'B' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n + 1 = 11",
    &["a: a.n + 1 = 11 (full scan)"]
)]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.k IN (SELECT k FROM s)", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE 1 = 1", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.nope = 1", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k", &[])]
#[case("SELECT * FROM l a WHERE a.v = 'b'", &[])]
#[case("SELECT * FROM l a RIGHT JOIN r b ON a.k = b.k WHERE a.v = 'b'", &[])]
#[case("SELECT * FROM l a FULL JOIN r b ON a.k = b.k WHERE a.v = 'b'", &[])]
#[case("SELECT * FROM l a JOIN r b USING (k) WHERE a.v = 'b'", &[])]
#[case("SELECT * FROM l a, r a WHERE a.v = 'b'", &[])]
#[case("SELECT * FROM (SELECT * FROM l) a JOIN r b ON a.k = b.k WHERE a.v = 'b'", &[])]
// Comma joins and chains.
#[case(
    "SELECT * FROM l a, r b WHERE a.k = b.k AND b.w = 'z'",
    &["b: b.w = 'z' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k JOIN s c ON b.k = c.k WHERE c.z = 'q' AND a.n > 10",
    &["a: a.n > 10 (full scan)", "c: c.z = 'q' (full scan)"]
)]
// Unqualified names go to their owner; a clash goes to the first table.
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE w = 'z'", &["b: w = 'z' (full scan)"])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE k = '2'", &["a: k = '2' (full scan)"])]
// Constants are folded.
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n = 5 + 5",
    &["a: a.n = 10 (full scan)"]
)]
fn explain_reports_pushed_filters(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = fixture();
    assert_eq!(pushed(&store, sql), expected, "{sql}");
}

#[test]
fn explain_uses_indexes_for_pushed_blocks_filters() {
    let store = fixture();
    let got = pushed(
        &store,
        "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
         WHERE b.block_type = 'code' AND d.id = 0",
    );
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got[0].starts_with("b: b.block_type = 'code' AND b.document_id = 0 (BitmapIndex"),
        "{got:?}"
    );
    assert_eq!(got[1], "d: d.id = 0 (full scan)");
}

#[test]
fn explain_for_builtin_links_and_documents() {
    let store = fixture();
    let got = pushed(
        &store,
        "SELECT * FROM documents d JOIN links k ON k.document_id = d.id \
         WHERE k.url = 'u2' AND d.title = 'B'",
    );
    assert_eq!(
        got,
        vec![
            "d: d.title = 'B' (full scan)".to_string(),
            "k: k.url = 'u2' AND k.document_id IN (1) (full scan)".to_string()
        ]
    );
}

#[test]
fn explain_still_describes_the_where_for_joined_queries() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT * FROM blocks b JOIN documents d ON d.id = b.document_id \
             WHERE b.block_type = 'code'",
        )
        .unwrap();
    let rows = out.text_rows();
    assert!(rows.iter().any(|r| r[0].ends_with(":pushdown")), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r[0].ends_with(":where") && r[1].contains("re-evaluated after join")),
        "{rows:?}"
    );
    // The zone-map and recheck notes only describe single-table scans.
    assert!(
        !rows.iter().any(|r| r[0].ends_with(":zone-map")),
        "{rows:?}"
    );
}

#[test]
fn explain_analyze_runs_a_pushed_join() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT * FROM l a JOIN r b ON a.k = b.k \
             WHERE a.v = 'b' AND b.w = 'z'",
        )
        .unwrap();
    let rows = out.text_rows();
    let actual = rows.iter().find(|r| r[0] == "actual:rows").unwrap();
    assert_eq!(actual[1], "1 row(s) returned");
    assert!(rows.iter().any(|r| r[0].ends_with(":pushdown")), "{rows:?}");
}

#[test]
fn parameters_and_constants_in_pushed_filters() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n = 2 * 10 AND b.w = lower('Z')",
        "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n > -1 AND b.n < +100",
        "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'it''s' OR a.v = 'b'",
    ] {
        let got = engine.execute(sql).unwrap();
        let want = engine
            .execute(&copies(
                &sql.replace(" l a", " {l} a").replace(" r b", " {r} b"),
            ))
            .unwrap();
        assert_eq!(sorted(&got), sorted(&want), "{sql}");
    }
}

#[test]
fn case_and_quoting_of_table_names_and_aliases() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "SELECT * FROM L a JOIN R b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'",
        "SELECT * FROM \"l\" \"A\" JOIN \"r\" \"B\" ON \"A\".k = \"B\".k WHERE \"A\".v = 'b'",
        "SELECT * FROM l AS a JOIN r AS b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'",
    ] {
        let got = engine.execute(sql).unwrap();
        let want = engine
            .execute("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b' AND b.w = 'z'")
            .unwrap();
        if sql.contains("\"A\"") {
            let reference = engine
                .execute("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b'")
                .unwrap();
            assert_eq!(sorted(&got), sorted(&reference), "{sql}");
        } else {
            assert_eq!(sorted(&got), sorted(&want), "{sql}");
        }
    }
}

#[test]
fn recreated_tables_are_planned_afresh() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'b'";
    let before = engine.execute(sql).unwrap();
    assert_eq!(before.columns.len(), 8);
    engine.execute("DROP TABLE l").unwrap();
    engine
        .execute("CREATE TABLE l (k TEXT, v TEXT, extra TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO l VALUES ('2', 'b', 'e')")
        .unwrap();
    let after = engine.execute(sql).unwrap();
    assert_eq!(after.columns.len(), 7);
    assert_eq!(after.rows.len(), 2);
    engine.execute("DROP TABLE r").unwrap();
    assert!(engine.execute(sql).is_err());
}

#[test]
fn transactions_roll_back_pushed_queries_consistently() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT count(*) FROM l a JOIN r b ON a.k = b.k WHERE a.v = 'new'";
    engine.execute("BEGIN").unwrap();
    engine
        .execute("INSERT INTO l VALUES (7, '1', 'new', 1)")
        .unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows(),
        vec![vec!["1".to_string()]]
    );
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows(),
        vec![vec!["0".to_string()]]
    );
}

#[rstest]
// An ON conjunct on the joined table, with and without a WHERE
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'z' WHERE a.n > 10")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.n > 10 AND b.w <> 'y'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND (b.w = 'x' OR b.n = 30)")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.n IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'z' WHERE b.w IS NULL")]
// Nothing in the right table passes: every left row is NULL-extended
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'none'")]
#[case("SELECT a.v, b.w FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'none'")]
#[case("SELECT a.v, b.w FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w = 'none' LIMIT 2")]
#[case("SELECT count(b.w), count(*) FROM {l} a LEFT JOIN {r} b ON a.id = b.id AND b.w = 'none'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.id = b.id + 0 AND b.w = 'none'")]
// A condition on the preserved side of a LEFT JOIN must stay in the join
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND a.v = 'b'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND a.n > 10 AND b.w = 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND a.v = b.w")]
// Inner joins: either side
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND a.v = 'b'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND b.w = 'z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND a.n < 50 AND b.n > 10")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND a.v = 'b' WHERE b.w = 'y'")]
// Chains with outer joins in front
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k JOIN {s} c ON b.k = c.k AND b.w = 'z'")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k JOIN {s} c ON b.k = c.k AND c.z = 'r'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k LEFT JOIN {s} c ON b.k = c.k AND c.z = 'q'")]
#[case(
    "SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k LEFT JOIN {s} c \
     ON b.k = c.k AND c.z = 'none' AND b.w = 'z'"
)]
// Non-equi joins with single-table conjuncts in the ON
#[case("SELECT count(*) FROM {l} a JOIN {l2} b ON a.id < b.id AND b.id < 4 AND a.id < 3")]
#[case("SELECT * FROM {l} a JOIN {l2} b ON a.n < b.n AND b.n < 45 AND a.n > 10")]
#[case("SELECT * FROM {l} a LEFT JOIN {l2} b ON a.n < b.n AND b.n < 45 AND a.n > 10")]
#[case("SELECT count(*) FROM {l} a JOIN {l2} b ON a.id <> b.id AND a.v = 'a' AND b.v = 'b'")]
// A join in the middle of a chain
#[case(
    "SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND b.w <> 'y' \
     LEFT JOIN {s} c ON b.k = c.k AND c.z <> 'q' ORDER BY a.id, b.id, c.z"
)]
fn on_clause_conjuncts_match_unpushed(#[case] sql: &str) {
    let ordered = sql.contains("ORDER BY");
    let store = fixture();

    if sql.contains("LIMIT") {
        let engine = SqlEngine::new(&store).unwrap();
        let got = engine.execute(&real(sql)).unwrap();
        let want = engine.execute(&copies(sql)).unwrap();
        assert_eq!(got.columns, want.columns, "{sql}");
        assert_eq!(got.rows.len(), want.rows.len(), "{sql}");
    } else {
        check(&store, sql, ordered);
    }
}

#[test]
fn an_emptied_right_side_keeps_its_columns() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT a.id, b.w FROM l a LEFT JOIN r b ON a.k = b.k AND b.w = 'none' ORDER BY a.id",
        )
        .unwrap();
    assert_eq!(out.columns, vec!["id".to_string(), "w".to_string()]);
    assert_eq!(out.rows.len(), 5);
    assert!(out.rows.iter().all(|r| r[1] == Value::Null));
}

#[rstest]
// ON conjuncts are pushed to their own table...
#[case(
    "SELECT * FROM l a LEFT JOIN r b ON a.k = b.k AND b.w = 'z'",
    &["b: b.w = 'z' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k AND b.w = 'z' AND a.v = 'b'",
    &["a: a.v = 'b' (full scan)", "b: b.w = 'z' (full scan)"]
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k AND b.w = 'z' WHERE a.n > 10",
    &["a: a.n > 10 (full scan)", "b: b.w = 'z' (full scan)"]
)]
// ...but never to the preserved side of a LEFT JOIN, or across tables
#[case("SELECT * FROM l a LEFT JOIN r b ON a.k = b.k AND a.v = 'b'", &[])]
#[case("SELECT * FROM l a LEFT JOIN r b ON a.k = b.k AND a.v = b.w", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k AND (a.v = 'b' OR b.w = 'z')", &[])]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k", &[])]
// An inner join after a LEFT JOIN cannot filter the NULL-extended table
#[case(
    "SELECT * FROM l a LEFT JOIN r b ON a.k = b.k JOIN s c ON b.k = c.k AND b.w = 'z'",
    &[]
)]
#[case(
    "SELECT * FROM l a LEFT JOIN r b ON a.k = b.k JOIN s c ON b.k = c.k AND a.v = 'b'",
    &["a: a.v = 'b' (full scan)"]
)]
fn explain_reports_pushed_on_conjuncts(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = fixture();
    assert_eq!(pushed(&store, sql), expected, "{sql}");
}

#[rstest]
// An integer constant crosses a join key
#[case(
    "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id = 1",
    &["b: b.document_id = 1 (full scan)", "d: d.id = 1 (full scan)"]
)]
#[case(
    "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE b.document_id = 1",
    &["b: b.document_id = 1 (full scan)", "d: d.id = 1 (full scan)"]
)]
#[case(
    "SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE 1 = d.id",
    &["b: b.document_id = 1 (full scan)", "d: 1 = d.id (full scan)"]
)]
#[case(
    "SELECT b.content FROM {b} b, {d} d WHERE d.id = b.document_id AND d.id = 1",
    &["b: b.document_id = 1 (full scan)", "d: d.id = 1 (full scan)"]
)]
// ...along a chain
#[case(
    "SELECT * FROM {k} k JOIN {b} b ON b.id = k.block_id JOIN {d} d ON d.id = b.document_id \
     WHERE k.block_id = 2",
    &["k: k.block_id = 2 (full scan)", "b: b.id = 2 (full scan)"]
)]
// ...and through an outer join, in either direction
#[case(
    "SELECT * FROM {d} d LEFT JOIN {b} b ON b.document_id = d.id WHERE d.id = 1",
    &["d: d.id = 1 (full scan)", "b: b.document_id = 1 (full scan)"]
)]
#[case(
    "SELECT * FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id WHERE d.id = 1",
    &["b: b.document_id = 1 (full scan)"]
)]
// Not derived for non-integer columns
#[case(
    "SELECT * FROM l a JOIN r b ON a.id = b.id WHERE a.id = 2",
    &["a: a.id = 2 (full scan)"]
)]
// Any other filter on documents passes on the ids it leaves
#[case(
    "SELECT * FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id > 0",
    &["b: b.document_id IN (1) (full scan)", "d: d.id > 0 (full scan)"]
)]
#[case(
    "SELECT * FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id = 0 OR d.id = 1",
    &["b: b.document_id IN (0, 1) (full scan)", "d: d.id = 0 OR d.id = 1 (full scan)"]
)]
#[case(
    "SELECT * FROM {b} b JOIN {d} d ON d.id = b.document_id AND d.id = 1",
    &["b: b.document_id IN (1) (full scan)", "d: d.id = 1 (full scan)"]
)]
#[case(
    "SELECT * FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id = '1'",
    &["b: b.document_id IN (1) (full scan)", "d: d.id = '1' (full scan)"]
)]
fn explain_reports_propagated_constants(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = fixture();
    let got: Vec<String> = pushed(&store, sql)
        .into_iter()
        .map(|s| {
            s.replace("(BitmapIndex", "(full scan")
                .split(" (full scan")
                .next()
                .map(|p| format!("{p} (full scan)"))
                .unwrap_or(s)
        })
        .collect();
    assert_eq!(got, expected, "{sql}");
}

#[rstest]
#[case("SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id = 1")]
#[case("SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE d.id = 99")]
#[case("SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id WHERE b.document_id = 0")]
#[case("SELECT b.content FROM {b} b, {d} d WHERE d.id = b.document_id AND d.id = 1")]
#[case("SELECT b.content FROM {b} b JOIN {d} d ON d.id = b.document_id AND d.id = 1")]
#[case("SELECT b.id, d.id FROM {d} d LEFT JOIN {b} b ON b.document_id = d.id WHERE d.id = 1")]
#[case("SELECT b.id, d.id FROM {d} d LEFT JOIN {b} b ON b.document_id = d.id WHERE d.id = 99")]
#[case("SELECT b.id, d.id FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id WHERE d.id = 1")]
#[case(
    "SELECT b.id, d.id FROM {b} b LEFT JOIN {d} d ON d.id = b.document_id WHERE b.document_id = 1"
)]
#[case("SELECT b.id, k.url FROM {b} b LEFT JOIN {k} k ON k.block_id = b.id WHERE b.id = 2")]
#[case(
    "SELECT k.url, d.title FROM {k} k JOIN {b} b ON b.id = k.block_id \
     JOIN {d} d ON d.id = b.document_id WHERE k.block_id = 2"
)]
#[case(
    "SELECT k.url, d.title FROM {k} k JOIN {b} b ON b.id = k.block_id \
     JOIN {d} d ON d.id = b.document_id WHERE d.id = 1"
)]
#[case(
    "SELECT * FROM {d} d JOIN {b} b ON b.document_id = d.id JOIN {k} k ON k.document_id = d.id \
     WHERE k.document_id = 0"
)]
#[case(
    "SELECT d.id, b.id FROM {d} d JOIN {b} b ON b.document_id = d.id WHERE d.id = 1 AND b.depth = 1"
)]
#[case("SELECT d.id FROM {d} d JOIN {b} b ON b.document_id = d.id WHERE d.id = 1 AND b.id = 2")]
// A custom table joined on an integer key of a built-in one
#[case("SELECT b.id, l.v FROM {b} b JOIN {l} l ON l.id = b.document_id WHERE b.document_id = 1")]
#[case("SELECT b.id, l.v FROM {b} b JOIN {l} l ON l.id = b.id WHERE b.id = 2")]
fn propagated_constants_match_unpushed(#[case] sql: &str) {
    check(&fixture(), sql, false);
}

#[test]
fn propagated_constants_use_the_blocks_index() {
    let store = fixture();
    let got = pushed(
        &store,
        "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
         WHERE d.id = 0 AND b.block_type = 'code'",
    );
    assert!(
        got.iter()
            .any(|g| g.starts_with("b: b.block_type = 'code' AND b.document_id = 0 (BitmapIndex")),
        "{got:?}"
    );
}

#[test]
fn propagated_constants_give_the_expected_rows() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
             WHERE d.id = 1 AND b.block_type = 'code'",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["func b() {}".to_string()]]);
    let out = engine
        .execute(
            "SELECT d.id, b.id FROM documents d LEFT JOIN blocks b ON b.document_id = d.id \
             WHERE d.id = 99",
        )
        .unwrap();
    assert!(out.rows.is_empty());
}

#[test]
fn an_emptied_inner_join_still_has_columns() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT * FROM l a JOIN r b ON a.k = b.k AND a.v = 'none'")
        .unwrap();
    assert!(out.rows.is_empty());
    assert_eq!(out.columns.len(), 8);
}

#[rstest]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n + 10 = 30")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n - b.n < 0 AND a.n * 2 > 30")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n * 2 + 1 BETWEEN 20 AND 45")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n + b.n > 40")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v || b.w = 'bz'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.v || '!' = 'b!'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE lower(b.w) = 'z' AND upper(a.v) = 'B'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE length(b.w) = 1 AND abs(a.n - 30) < 15")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE trim(a.v) = 'b'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE upper(a.n) = '20'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE upper(a.v) = upper(b.w)")]
// NULL operands: arithmetic and functions give NULL, which is not truthy
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n + 1 IS NULL")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE NOT (a.n + 1 = 21)")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE lower(a.v) IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE a.n + 10 > 25")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k WHERE lower(b.w) IS NULL")]
#[case("SELECT * FROM {l} a LEFT JOIN {r} b ON a.k = b.k AND upper(b.w) = 'Z'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k AND a.n + b.n > 40 AND b.n * 1 < 60")]
// Not pure or not row-local
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n / 10 = 2")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE coalesce(a.v, 'x') = 'b'")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n < round(100)")]
#[case("SELECT * FROM {l} a JOIN {r} b ON a.k = b.k WHERE a.n + (SELECT max(n) FROM r) > 60")]
fn arithmetic_and_pure_functions_match_unpushed(#[case] sql: &str) {
    check(&fixture(), sql, false);
}

#[rstest]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n * 2 > 30", true)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE lower(trim(b.w)) = 'z'",
    true
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE abs(a.n) > 1 AND length(b.w) = 1",
    true
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.v || b.w = 'bz'",
    false
)]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n / 10 = 2", false)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE coalesce(a.v, 'x') = 'b'",
    false
)]
#[case(
    "SELECT * FROM l a JOIN r b ON a.k = b.k WHERE a.n < round(100)",
    false
)]
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k WHERE max(a.n) > 1", false)]
#[case(
    "SELECT * FROM l a LEFT JOIN r b ON a.k = b.k WHERE lower(b.w) = 'z'",
    false
)]
fn explain_reports_expression_pushdown(#[case] sql: &str, #[case] pushed_down: bool) {
    let store = fixture();
    let got = pushed(&store, sql);
    assert_eq!(!got.is_empty(), pushed_down, "{sql}: {got:?}");
}
