use super::*;
use crate::QueryLimits;
use std::time::Instant;

fn fixture() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, k INT, s TEXT)",
        "INSERT INTO t SELECT value, value % 7, 'x' || (value % 3) FROM generate_series(1, 200)",
        "INSERT INTO t VALUES (201, NULL, NULL), (202, 1, '')",
        "CREATE TABLE nothing (id INT, k INT, s TEXT)",
    ] {
        engine.execute(sql).unwrap();
    }

    drop(engine);
    store
}

// A CTE is never streamed, so it shows what the table should give.
#[rstest]
#[case("SELECT id, s FROM {t} WHERE k > 3")]
#[case("SELECT * FROM {t} WHERE id = 5")]
#[case("SELECT * FROM {t} WHERE id = 999")]
#[case("SELECT * FROM {t} WHERE k IS NULL")]
#[case("SELECT DISTINCT k, s FROM {t}")]
#[case("SELECT DISTINCT s FROM {t} LIMIT 2 OFFSET 1")]
#[case("SELECT id FROM {t} LIMIT 0")]
#[case("SELECT id FROM {t} ORDER BY k DESC, id LIMIT 5 OFFSET 2")]
#[case("SELECT id, k + 1 AS n FROM {t} ORDER BY n, id LIMIT 4")]
#[case("SELECT id FROM {t} ORDER BY k, id")]
#[case("SELECT count(*), sum(k), min(s), max(id) FROM {t}")]
#[case("SELECT count(*) FROM {t} WHERE id > 1000")]
#[case("SELECT k, count(*) FROM {t} GROUP BY k ORDER BY k")]
#[case("SELECT k, sum(id) AS n FROM {t} GROUP BY k HAVING sum(id) > 2900 ORDER BY n DESC LIMIT 3")]
#[case("SELECT s, count(DISTINCT k) FROM {t} WHERE id > 1000 GROUP BY s")]
#[case("SELECT x.id FROM {t} x WHERE x.k IN (SELECT 2) AND x.id < 30")]
#[case("SELECT id FROM {t} WHERE id = (SELECT max(id) FROM {t})")]
#[case("SELECT id, row_number() OVER (PARTITION BY k ORDER BY id) FROM {t}")]
#[case("SELECT missing FROM {t}")]
#[case("SELECT id FROM {t} WHERE missing = 1")]
#[case("SELECT id FROM {t} ORDER BY missing LIMIT 1")]
#[case("SELECT count(*) FROM {t} GROUP BY missing")]
fn a_table_read_alone_gives_what_a_copy_of_it_does(
    #[case] sql: &str,
    #[values("t", "nothing")] table: &str,
) {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |sql: String| {
        engine
            .execute(&sql)
            .map(|out| (out.columns, out.rows))
            .map_err(|_| ())
    };

    assert_eq!(
        run(sql.replace("{t}", table)),
        run(format!(
            "WITH copy AS (SELECT * FROM {table}) {}",
            sql.replace("{t}", "copy")
        )),
    );
}

#[test]
fn a_cte_hides_a_table_of_its_name() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("WITH t AS (SELECT 1 AS id) SELECT count(*) FROM t")
        .unwrap();

    assert_eq!(out.text_rows(), [["1"]]);
}

// 'a' sorts first or last, so a single ranking never puts it second.
#[rstest]
#[case::table("t")]
#[case::blocks("blocks")]
fn a_volatile_sort_key_ranks_rows_once(#[case] table: &str) {
    let mut store = DocumentStore::new();
    store.add_str("a\n\nb\n\nc\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (content TEXT)").unwrap();
    engine
        .execute("INSERT INTO t VALUES ('a'), ('b'), ('c')")
        .unwrap();
    let sql = format!(
        "SELECT content FROM {table} \
         ORDER BY CASE WHEN content = 'a' THEN random() ELSE 0.5 END, content LIMIT 1 OFFSET 1"
    );

    for _ in 0..100 {
        assert_ne!(engine.execute(&sql).unwrap().text_rows(), [["a"]]);
    }
}

#[test]
fn a_streamed_table_minds_the_deadline() {
    let store = fixture();
    let engine = SqlEngine::new(&store).unwrap().with_limits(QueryLimits {
        deadline: Some(Instant::now()),
        ..Default::default()
    });

    assert!(
        engine
            .execute("SELECT k, count(*) FROM t GROUP BY k")
            .is_err()
    );
}
