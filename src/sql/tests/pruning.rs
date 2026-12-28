use super::*;
use crate::sql::parsed::ParsedStatement;
use crate::sql::rows::PRUNING_OFF;

// Joined tables are cut down to the columns a statement names. Every query
// here must give the same answer with pruning switched off.

const MD_A: &str = "---\ntags: [t]\n---\n# A\n\nalpha beta\n\n```rust\nfn a() {}\n```\n\n[x](u1)\n";
const MD_B: &str = "# B\n\n## B2\n\nbeta gamma\n\n```go\nfunc b() {}\n```\n\n[y](u2)\n";

fn fixture() -> DocumentStore {
    let mut store = DocumentStore::new();
    store.add_str(MD_A).unwrap();
    store.add_str(MD_B).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE l (id INTEGER, k TEXT, v TEXT, n INTEGER)",
        "CREATE TABLE r (id INTEGER, k TEXT, w TEXT, n INTEGER)",
        "INSERT INTO l VALUES (1,'1','a',10), (2,'2','b',20), (3,'3','c',NULL), (4,NULL,'d',40)",
        "INSERT INTO r VALUES (1,'1','x',10), (2,'2','y',NULL), (3,'2','z',30), (5,NULL,'n',50)",
        "CREATE VIEW lv AS SELECT id, k, v FROM l WHERE n > 5",
        "CREATE VIEW bv AS SELECT id, document_id, block_type, content FROM blocks",
    ] {
        engine.execute(sql).unwrap();
    }
    store
}

fn run(engine: &SqlEngine, sql: &str, pruning: bool) -> QueryOutput {
    PRUNING_OFF.with(|c| c.set(!pruning));
    let out = engine.execute(sql);
    PRUNING_OFF.with(|c| c.set(false));
    out.unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn sorted(out: &QueryOutput) -> Vec<String> {
    let mut rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
    rows.sort();
    rows
}

#[rstest]
// One table
#[case("SELECT v FROM l WHERE n > 10")]
#[case("SELECT count(*) FROM l")]
#[case("SELECT DISTINCT k FROM l ORDER BY k")]
#[case("SELECT v FROM l ORDER BY n DESC LIMIT 2")]
#[case("SELECT v, sum(n) OVER (ORDER BY id) FROM l")]
#[case("SELECT v FROM l WHERE EXISTS (SELECT 1 FROM r WHERE r.k = l.k)")]
#[case("SELECT v FROM l WHERE n > (SELECT avg(n) FROM l)")]
#[case("SELECT k, max(v) FROM l WHERE id > 0 GROUP BY k")]
#[case("SELECT v FROM l WHERE id = 2")]
// Columns named in different clauses
#[case("SELECT a.v FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT b.w FROM l a JOIN r b ON a.k = b.k WHERE a.n > 10")]
#[case("SELECT a.v, b.w FROM l a JOIN r b ON a.k = b.k ORDER BY b.n, a.id")]
#[case("SELECT a.v, count(*) FROM l a JOIN r b ON a.k = b.k GROUP BY a.v HAVING max(b.n) > 5")]
#[case("SELECT count(*) FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT 1 FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT count(*) FROM l a JOIN r b ON a.id < b.id")]
#[case("SELECT DISTINCT b.k FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT upper(a.v) || b.w AS x FROM l a JOIN r b ON a.k = b.k ORDER BY x")]
#[case("SELECT CASE WHEN a.n > 10 THEN b.w ELSE a.v END FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT a.id FROM l a JOIN r b ON a.k = b.k WHERE b.w IN ('y', 'z') AND a.v LIKE 'b%'")]
// Same short name on both sides
#[case("SELECT a.k, b.k, a.id, b.id FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT k FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT id FROM l a JOIN r b ON a.k = b.k ORDER BY id")]
#[case("SELECT a.n FROM l a JOIN r b ON a.k = b.k WHERE b.n IS NULL")]
// Outer joins, chains, comma and cross joins
#[case("SELECT a.v, b.w FROM l a LEFT JOIN r b ON a.k = b.k")]
#[case("SELECT a.v FROM l a LEFT JOIN r b ON a.k = b.k WHERE b.w IS NULL")]
#[case("SELECT a.v, b.w FROM l a LEFT JOIN r b ON a.k = b.k AND b.w = 'none'")]
#[case("SELECT a.v, c.w FROM l a JOIN l b ON a.id = b.id JOIN r c ON b.k = c.k")]
#[case("SELECT a.v, b.w FROM l a, r b WHERE a.k = b.k")]
#[case("SELECT count(*) FROM l a CROSS JOIN r b")]
#[case("SELECT a.v FROM l a JOIN r b ON a.k = b.k JOIN r c ON c.id = a.id")]
// Window functions and subqueries read columns too
#[case(
    "SELECT a.v, row_number() OVER (PARTITION BY a.k ORDER BY b.id) FROM l a JOIN r b ON a.k = b.k"
)]
#[case(
    "SELECT a.v FROM l a JOIN r b ON a.k = b.k QUALIFY row_number() OVER (PARTITION BY a.k ORDER BY b.n) = 1"
)]
#[case("SELECT a.v FROM l a JOIN r b ON a.k = b.k WHERE b.n IN (SELECT n FROM r WHERE w <> 'x')")]
#[case("SELECT a.v, (SELECT max(n) FROM r WHERE r.k = a.k) FROM l a JOIN r b ON a.id = b.id")]
#[case(
    "SELECT a.v FROM l a JOIN r b ON a.k = b.k WHERE EXISTS (SELECT 1 FROM r z WHERE z.id = b.id AND z.w = a.v)"
)]
#[case("SELECT x.v FROM (SELECT a.v, b.w FROM l a JOIN r b ON a.k = b.k) x WHERE x.w = 'z'")]
#[case("WITH j AS (SELECT a.v, b.w FROM l a JOIN r b ON a.k = b.k) SELECT w FROM j ORDER BY w")]
#[case("SELECT a.v FROM l a JOIN r b ON a.k = b.k UNION ALL SELECT w FROM r")]
// Stars keep everything
#[case("SELECT * FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT a.* FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT a.v, b.* FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT * FROM (SELECT a.v FROM l a JOIN r b ON a.k = b.k) x")]
#[case("SELECT * FROM l a JOIN r b USING (k)")]
#[case("SELECT * FROM l a NATURAL JOIN r b")]
// Views are not pruned by the caller's columns
#[case("SELECT a.v, b.w FROM lv a JOIN r b ON a.k = b.k")]
#[case("SELECT a.v FROM lv a JOIN r b ON a.k = b.k")]
#[case("SELECT b.w FROM lv a JOIN r b ON a.id = b.id WHERE a.v = 'b'")]
#[case(
    "SELECT x.content FROM bv x JOIN documents d ON d.id = x.document_id WHERE x.block_type = 'code'"
)]
// blocks, documents, links
#[case(
    "SELECT d.title, b.content FROM blocks b JOIN documents d ON d.id = b.document_id WHERE b.block_type = 'code'"
)]
#[case(
    "SELECT d.path, count(*) FROM blocks b JOIN documents d ON d.id = b.document_id GROUP BY d.path"
)]
#[case("SELECT count(*) FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case("SELECT k.url, b.content FROM links k JOIN blocks b ON b.id = k.block_id")]
#[case("SELECT b.properties FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case("SELECT b.content_hash, d.id FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case(
    "SELECT b.anchor, b.pre, b.post, b.depth FROM blocks b JOIN documents d ON d.id = b.document_id"
)]
#[case(
    "SELECT d.tags, d.frontmatter_keys FROM documents d JOIN blocks b ON b.document_id = d.id WHERE b.depth = 1"
)]
#[case(
    "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id WHERE match(b.content, 'beta')"
)]
#[case(
    "SELECT b.content, bm25(b.content, 'beta') AS s FROM blocks b JOIN documents d ON d.id = b.document_id WHERE match(b.content, 'beta') ORDER BY s DESC"
)]
#[case(
    "SELECT h.content, c.content FROM blocks h JOIN blocks c ON c.document_id = h.document_id WHERE h.block_type = 'heading' AND c.block_type = 'code'"
)]
#[case("SELECT b.content, l.v FROM blocks b JOIN l ON l.id = b.document_id")]
// A quoted dotted name keeps its own column
#[case(
    "SELECT a.\"user.id\" FROM (SELECT 1 AS k, 7 AS \"user.id\") a CROSS JOIN (SELECT 99 AS id) b"
)]
// Limits take another path through the join
#[case("SELECT a.v, b.w FROM l a JOIN r b ON a.k = b.k ORDER BY a.id, b.id LIMIT 2")]
#[case(
    "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id ORDER BY b.id LIMIT 3"
)]
fn pruning_does_not_change_results(#[case] sql: &str) {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let pruned = run(&engine, sql, true);
    let full = run(&engine, sql, false);
    assert_eq!(pruned.columns, full.columns, "{sql}");

    if sql.contains("ORDER BY") && !sql.contains("UNION") {
        assert_eq!(pruned.rows, full.rows, "{sql}");
    } else {
        assert_eq!(sorted(&pruned), sorted(&full), "{sql}");
    }
}

#[rstest]
#[case("SELECT a.id FROM l a JOIN r b ON a.k = b.k WHERE b.nope = 1")]
#[case("SELECT a.nope FROM l a JOIN r b ON a.k = b.k")]
#[case("SELECT nope FROM l a JOIN r b ON a.k = b.k")]
fn unknown_columns_still_fail(#[case] sql: &str) {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();

    for pruning in [true, false] {
        PRUNING_OFF.with(|c| c.set(!pruning));
        let error = engine.execute(sql).unwrap_err();
        PRUNING_OFF.with(|c| c.set(false));
        assert!(
            error.to_string().contains("unknown column"),
            "{sql}: {error}"
        );
    }
}

#[test]
fn pruned_joins_see_data_changes_and_transactions() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT a.v FROM l a JOIN r b ON a.k = b.k WHERE b.w = 'z'";
    assert_eq!(engine.execute(sql).unwrap().rows.len(), 1);
    engine.execute("BEGIN").unwrap();
    engine
        .execute("UPDATE l SET v = 'zz' WHERE id = 2")
        .unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows(),
        vec![vec!["zz".to_string()]]
    );
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows(),
        vec![vec!["b".to_string()]]
    );
}

#[test]
fn write_statements_read_whole_rows() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE out AS SELECT a.id, b.w FROM l a JOIN r b ON a.k = b.k")
        .unwrap();
    assert_eq!(engine.execute("SELECT * FROM out").unwrap().rows.len(), 3);
    engine
        .execute("INSERT INTO out SELECT a.id, b.w FROM l a JOIN r b ON a.k = b.k WHERE a.id = 1")
        .unwrap();
    assert_eq!(engine.execute("SELECT * FROM out").unwrap().rows.len(), 4);
    engine
        .execute("UPDATE l SET v = 'u' WHERE id IN (SELECT a.id FROM l a JOIN r b ON a.k = b.k)")
        .unwrap();
    assert_eq!(
        engine
            .execute("SELECT count(*) FROM l WHERE v = 'u'")
            .unwrap()
            .text_rows(),
        vec![vec!["2".to_string()]]
    );
}

fn referenced(sql: &str) -> Option<Vec<String>> {
    let parsed = ParsedStatement::parse(sql).unwrap();
    let set = parsed.referenced_columns()?;
    let mut names: Vec<String> = set.iter().map(|s| s.to_string()).collect();
    names.sort();
    Some(names)
}

#[rstest]
#[case("SELECT a.v FROM l a JOIN r b ON a.k = b.k WHERE b.W > 1", Some(&["k", "v", "w"][..]))]
#[case("SELECT count(*) FROM l", Some(&[][..]))]
#[case("SELECT * FROM l", None)]
#[case("SELECT a.* FROM l a", None)]
#[case("SELECT a.v FROM l a JOIN r USING (k)", None)]
#[case("SELECT a.v FROM l a NATURAL JOIN r", None)]
#[case("SELECT bm25(content, 'x') FROM blocks", None)]
#[case("UPDATE l SET v = 'x' WHERE id = 1", None)]
#[case("DELETE FROM l WHERE id = 1", None)]
#[case("INSERT INTO l SELECT * FROM l", None)]
fn referenced_columns_of_a_statement(#[case] sql: &str, #[case] expected: Option<&[&str]>) {
    assert_eq!(
        referenced(sql),
        expected.map(|e| e.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        "{sql}"
    );
}

fn rows(columns: &[&str], values: &[&[i64]]) -> Vec<crate::sql::value::Row> {
    let columns = crate::sql::column::qualified_columns("a", columns);
    values
        .iter()
        .map(|v| crate::sql::value::Row {
            columns: columns.clone(),
            values: v.iter().map(|n| Value::Int(*n)).collect(),
        })
        .collect()
}

fn column_names(row: &crate::sql::value::Row) -> Vec<&str> {
    row.columns.iter().map(|c| c.name()).collect()
}

fn with_referenced(names: Option<&[&str]>, f: impl FnOnce()) {
    let set = names.map(|n| {
        std::sync::Arc::new(
            n.iter()
                .map(|s| Box::<str>::from(*s))
                .collect::<rustc_hash::FxHashSet<_>>(),
        )
    });
    let _scope = crate::sql::context::ContextScope::enter(|c| c.columns = set);
    f();
}

#[test]
fn prune_keeps_only_the_named_columns() {
    with_referenced(Some(&["y", "z"]), || {
        let mut r = rows(&["x", "Y", "z"], &[&[1, 2, 3], &[4, 5, 6]]);
        crate::sql::scan::prune_to_referenced(&mut r);
        assert_eq!(column_names(&r[0]), ["Y", "z"]);
        assert_eq!(r[0].values, vec![Value::Int(2), Value::Int(3)]);
        assert_eq!(r[1].values, vec![Value::Int(5), Value::Int(6)]);
        assert!(std::sync::Arc::ptr_eq(&r[0].columns, &r[1].columns));
    });
}

#[test]
fn prune_keeps_one_column_when_none_is_named() {
    with_referenced(Some(&[]), || {
        let mut r = rows(&["x", "y"], &[&[1, 2]]);
        crate::sql::scan::prune_to_referenced(&mut r);
        assert_eq!(column_names(&r[0]), ["x"]);
        assert_eq!(r[0].values, vec![Value::Int(1)]);
    });
}

#[test]
fn prune_leaves_rows_alone_when_it_cannot_know_the_columns() {
    // No set: wildcard, USING, bm25 or a write statement.
    with_referenced(None, || {
        let mut r = rows(&["x", "y"], &[&[1, 2]]);
        crate::sql::scan::prune_to_referenced(&mut r);
        assert_eq!(r[0].values.len(), 2);
    });
    // Everything named.
    with_referenced(Some(&["x", "y"]), || {
        let mut r = rows(&["x", "y"], &[&[1, 2]]);
        let before = r[0].columns.clone();
        crate::sql::scan::prune_to_referenced(&mut r);
        assert!(std::sync::Arc::ptr_eq(&before, &r[0].columns));
    });
    // Rows that do not share one column set are not touched.
    with_referenced(Some(&["x"]), || {
        let mut r = rows(&["x", "y"], &[&[1, 2]]);
        r.extend(rows(&["x", "y"], &[&[3, 4]]));
        crate::sql::scan::prune_to_referenced(&mut r);
        assert_eq!(r[0].values.len(), 2);
        assert_eq!(r[1].values.len(), 2);
    });
    let mut none: Vec<crate::sql::value::Row> = Vec::new();
    crate::sql::scan::prune_to_referenced(&mut none);
}
