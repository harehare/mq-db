//! Rules that hold for any documents and any query, checked on generated ones.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;

/// 64 cases each, or as many as `PROPTEST_CASES` asks for.
fn config() -> ProptestConfig {
    match std::env::var_os("PROPTEST_CASES") {
        Some(_) => ProptestConfig::default(),
        None => ProptestConfig::with_cases(64),
    }
}

type Rows = Vec<Vec<Value>>;

fn query(store: &DocumentStore, sql: &str) -> Rows {
    SqlEngine::new(store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
}

fn word() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["alpha", "Alpha", "beta", "alpha beta", "7", "日本語"])
}

fn markdown() -> impl Strategy<Value = String> {
    let block = prop_oneof![
        3 => (1usize..=4, word()).prop_map(|(depth, w)| format!("{} {w}", "#".repeat(depth))),
        3 => word().prop_map(str::to_string),
        2 => (prop::sample::select(vec!["rust", "sh", ""]), word())
            .prop_map(|(lang, w)| format!("```{lang}\n{w}\n```")),
        1 => word().prop_map(|w| format!("- {w}\n- beta")),
        1 => word().prop_map(|w| format!("> {w}")),
        1 => word().prop_map(|w| format!("| a | b |\n| - | - |\n| {w} | 1 |")),
    ];
    prop::collection::vec(block, 0..9).prop_map(|blocks| blocks.join("\n\n"))
}

fn store_of(documents: &[String]) -> DocumentStore {
    let mut store = DocumentStore::new();

    for text in documents {
        store.add_str(text).unwrap();
    }

    store
}

fn block_condition() -> impl Strategy<Value = String> {
    let kind = || prop::sample::select(vec!["heading", "paragraph", "code", "list", "table_cell"]);
    let atom = prop_oneof![
        1 => kind().prop_map(|k| format!("block_type = '{k}'")),
        1 => (kind(), kind()).prop_map(|(a, b)| format!("block_type IN ('{a}', '{b}')")),
        3 => (0..5).prop_map(|n| format!("depth = {n}")),
        1 => Just("depth IS NULL".to_string()),
        1 => prop::sample::select(vec!["rust", "sh", ""]).prop_map(|l| format!("lang = '{l}'")),
        1 => word().prop_map(|w| format!("content = '{w}'")),
        1 => word().prop_map(|w| format!("content LIKE '%{w}%'")),
        1 => word().prop_map(|w| format!("match(content, '{w}')")),
        1 => (0..12).prop_map(|n| format!("pre = {n}")),
        1 => (0..12).prop_map(|n| format!("post < {n}")),
        1 => (0..12, 0..12).prop_map(|(a, b)| format!("pre BETWEEN {a} AND {b}")),
        1 => (0..4).prop_map(|n| format!("document_id = {n}")),
    ];
    conditions(atom)
}

/// Half are a single test, the form most likely to use an index.
fn conditions(atom: impl Strategy<Value = String> + 'static) -> impl Strategy<Value = String> {
    let atom = atom.boxed();
    let combined = atom.clone().prop_recursive(3, 8, 2, |inner| {
        prop_oneof![
            3 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} AND {b})")),
            1 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} OR {b})")),
            1 => inner.prop_map(|a| format!("(NOT {a})")),
        ]
    });
    prop_oneof![atom, combined]
}

/// Conditions over `d` (documents), `b` (blocks) and both, to be `AND`ed.
fn document_block_conditions() -> impl Strategy<Value = Vec<String>> {
    let atom = prop_oneof![
        word().prop_map(|w| format!("d.title = '{w}'")),
        word().prop_map(|w| format!("d.title LIKE '%{w}%'")),
        (0..4).prop_map(|n| format!("d.id = {n}")),
        (0..6).prop_map(|n| format!("d.block_count > {n}")),
        word().prop_map(|w| format!("b.content = '{w}'")),
        Just("b.content = '!'".to_string()),
        word().prop_map(|w| format!("b.content ILIKE '%{w}%'")),
        (1..4).prop_map(|n| format!("b.depth = {n}")),
        prop::sample::select(vec!["heading", "paragraph", "code"])
            .prop_map(|k| format!("b.block_type = '{k}'")),
        (0..4).prop_map(|n| format!("b.document_id = {n}")),
        (0..8).prop_map(|n| format!("b.pre < {n}")),
        Just("d.id = b.document_id".to_string()),
        Just("d.id = b.depth".to_string()),
        Just("d.title = b.content".to_string()),
        (prop::sample::select(vec!["LIKE", "ILIKE"]), word())
            .prop_map(|(like, w)| format!("d.title {like} '%{w}%' ESCAPE b.content")),
    ]
    .boxed();
    // Correlated on its own often enough to be met by some rows.
    let escaped =
        word().prop_map(|w| format!("d.title LIKE '%{w}%' ESCAPE b.content AND b.content = '!'"));
    let atom = prop_oneof![8 => atom, 1 => escaped].boxed();
    let either = (atom.clone(), atom.clone()).prop_map(|(x, y)| format!("({x} OR {y})"));
    let negated = atom.clone().prop_map(|x| format!("(NOT {x})"));
    prop::collection::vec(prop_oneof![6 => atom, 1 => either, 1 => negated], 0..4)
}

/// A cell as SQL. Equal numbers come in several types.
fn cell() -> impl Strategy<Value = String> {
    prop_oneof![
        2 => Just("NULL".to_string()),
        5 => (-1i64..4).prop_map(|n| n.to_string()),
        1 => (0i64..3).prop_map(|n| format!("{n}.0")),
        1 => (0i64..3).prop_map(|n| format!("'{n}'")),
        1 => prop::sample::select(vec!["'a'", "'b'"]).prop_map(str::to_string),
    ]
}

/// `WITH t(k, x, y)`, whose `k` counts the rows from 1.
fn table(cell: impl Strategy<Value = String> + 'static) -> impl Strategy<Value = String> {
    let cell = cell.boxed();
    prop::collection::vec((cell.clone(), cell), 1..8).prop_map(|rows| {
        let rows: Vec<String> = rows
            .iter()
            .zip(1..)
            .map(|((x, y), k)| format!("({k}, {x}, {y})"))
            .collect();
        format!("WITH t(k, x, y) AS (VALUES {})", rows.join(", "))
    })
}

fn join_condition() -> impl Strategy<Value = String> {
    let side = || {
        prop::sample::select(vec![
            "a.k",
            "a.x",
            "a.y",
            "b.k",
            "b.x",
            "b.y",
            "a.k + 1",
            "b.k - 1",
            "a.x || ''",
            "coalesce(b.x, 1)",
            "a.k + b.k",
            "2",
        ])
    };
    let operator = prop_oneof![4 => Just("="), 1 => Just("<"), 1 => Just("<>"), 1 => Just(">=")];
    conditions((side(), operator, side()).prop_map(|(l, op, r)| format!("{l} {op} {r}")))
}

/// Rows whose last column is true, without that column.
fn where_last_is_true(rows: Rows) -> Rows {
    rows.into_iter()
        .filter_map(|mut row| (row.pop() == Some(Value::Bool(true))).then_some(row))
        .collect()
}

#[derive(Debug, Clone)]
enum Edit {
    Write(usize, String),
    Remove(usize),
    InsertRows(usize),
    Reopen,
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        5 => (0usize..4, markdown()).prop_map(|(file, text)| Edit::Write(file, text)),
        2 => (0usize..4).prop_map(Edit::Remove),
        2 => prop_oneof![1usize..4, 300usize..900].prop_map(Edit::InsertRows),
        1 => Just(Edit::Reopen),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn every_way_of_reading_blocks_gives_the_same_rows(
        documents in prop::collection::vec(markdown(), 1..4),
        conditions in prop::collection::vec(block_condition(), 1..10),
    ) {
        let memory = store_of(&documents);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.mq-db");
        memory.save(&path).unwrap();
        let eager = DocumentStore::load(&path).unwrap();

        for condition in conditions {
            let sql = format!("SELECT id, content FROM blocks WHERE {condition}");
            // In the SELECT list, a condition uses no index and skips no document.
            let expected = where_last_is_true(query(
                &memory,
                &format!("SELECT id, content, {condition} FROM blocks"),
            ));
            prop_assert_eq!(&query(&memory, &sql), &expected, "in memory: {}", condition);
            prop_assert_eq!(&query(&eager, &sql), &expected, "loaded: {}", condition);

            for capacity in [1, usize::MAX] {
                let lazy = DocumentStore::open_lazy(&path).unwrap();
                lazy.set_doc_cache_capacity(capacity);

                for pass in 1..=2 {
                    prop_assert_eq!(
                        &query(&lazy, &sql), &expected,
                        "lazy, cache {}, pass {}: {}", capacity, pass, condition
                    );
                }
            }
        }
    }

    #[test]
    fn a_condition_splits_the_rows_into_true_false_and_null(
        documents in prop::collection::vec(markdown(), 1..4),
        condition in block_condition(),
    ) {
        let store = store_of(&documents);
        let mut parts: Vec<Value> = ["", "NOT ", "NULL IS NOT DISTINCT FROM "]
            .iter()
            .flat_map(|test| {
                query(&store, &format!("SELECT id FROM blocks WHERE {test}({condition})"))
            })
            .flatten()
            .collect();
        parts.sort_by_key(Value::as_i64);
        let all = query(&store, "SELECT id FROM blocks ORDER BY id").concat();

        prop_assert_eq!(parts, all, "{}", condition);
    }

    #[test]
    fn a_join_keeps_exactly_the_pairs_its_condition_accepts(
        table in table(cell()),
        on in join_condition(),
    ) {
        let store = DocumentStore::new();
        let pairs = where_last_is_true(query(
            &store,
            &format!("{table} SELECT a.k, b.k, {on} FROM t a CROSS JOIN t b"),
        ));
        let keys = query(&store, &format!("{table} SELECT k FROM t")).concat();
        let join = |kind: &str| {
            query(
                &store,
                &format!("{table} SELECT a.k, b.k FROM t a {kind} JOIN t b ON {on} ORDER BY 1, 2"),
            )
        };
        let unmatched = |side: usize| {
            keys.iter()
                .filter(|&k| pairs.iter().all(|pair| pair[side] != *k))
                .map(|k| {
                    let mut row = vec![Value::Null, Value::Null];
                    row[side] = k.clone();
                    row
                })
                .collect::<Rows>()
        };
        let sorted = |mut rows: Rows| {
            rows.sort_by_key(|row| (row[0].as_i64(), row[1].as_i64()));
            rows
        };

        prop_assert_eq!(join("INNER"), sorted(pairs.clone()), "INNER {}", on);
        prop_assert_eq!(join("LEFT"), sorted([pairs.clone(), unmatched(0)].concat()), "LEFT {}", on);
        prop_assert_eq!(join("RIGHT"), sorted([pairs.clone(), unmatched(1)].concat()), "RIGHT {}", on);
        prop_assert_eq!(
            join("FULL"),
            sorted([pairs.clone(), unmatched(0), unmatched(1)].concat()),
            "FULL {}", on
        );
    }

    #[test]
    fn a_join_of_documents_and_blocks_gives_the_same_rows_pushed_down_or_not(
        documents in prop::collection::vec(
            (word(), markdown(), prop::bool::weighted(0.8)).prop_map(|(title, text, bang)| {
                let bang = if bang { "!" } else { "" };
                format!("# {title}\n\n{text}\n\n{bang}\n")
            }),
            1..5,
        ),
        on in document_block_conditions(),
        filter in document_block_conditions(),
        kind in prop::sample::select(vec!["JOIN", "LEFT JOIN"]),
        blocks_first in prop::bool::ANY,
        limit in 1usize..4,
    ) {
        let memory = store_of(&documents);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.mq-db");
        memory.save(&path).unwrap();
        let lazy = DocumentStore::open_lazy(&path).unwrap();

        let on = [vec!["b.document_id = d.id".to_string()], on].concat().join(" AND ");
        let filter = if filter.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", filter.join(" AND "))
        };
        let select = |documents: &str, blocks: &str| {
            let (d, b) = (format!("{documents} d"), format!("{blocks} b"));
            let (left, right) = if blocks_first { (b, d) } else { (d, b) };
            format!("SELECT d.id, b.id FROM {left} {kind} {right} ON {on}{filter}")
        };
        let sql = select("documents", "blocks");
        // CTE copies are never pre-filtered.
        let unpushed = format!(
            "WITH cd AS (SELECT * FROM documents), cb AS (SELECT * FROM blocks) {}",
            select("cd", "cb")
        );
        let expected = query(&memory, &unpushed);

        for (name, store) in [("in memory", &memory), ("lazy", &lazy)] {
            prop_assert_eq!(&query(store, &sql), &expected, "{}: {}", name, sql);

            let limited = query(store, &format!("{sql} LIMIT {limit}"));
            prop_assert_eq!(limited.len(), expected.len().min(limit), "{}: {}", name, sql);
            prop_assert!(
                limited.iter().all(|row| expected.contains(row)),
                "{} LIMIT {}: {}: {:?} not in {:?}", name, limit, sql, limited, expected
            );
        }
    }

    #[test]
    fn under_lists_the_blocks_up_to_the_next_heading_of_the_same_level(
        documents in prop::collection::vec(markdown(), 1..3),
    ) {
        let store = store_of(&documents);
        let mut expected = Rows::new();
        let mut first_id = 0;

        for doc in store.documents() {
            for (i, heading) in doc.blocks.iter().enumerate() {
                let Some(depth) = heading.heading_depth() else {
                    continue;
                };
                let section = doc.blocks[i + 1..]
                    .iter()
                    .take_while(|b| b.heading_depth().is_none_or(|d| d > depth))
                    .count();
                expected.extend((1..=section).map(|n| {
                    vec![Value::Int(first_id + i as i64), Value::Int(first_id + (i + n) as i64)]
                }));
            }

            first_id += doc.blocks.len() as i64;
        }

        let found = query(
            &store,
            "SELECT h.id, b.id FROM blocks h JOIN blocks b ON b.document_id = h.document_id \
             AND under(b.pre, b.post, h.pre, h.post) WHERE h.block_type = 'heading' ORDER BY 1, 2",
        );
        prop_assert_eq!(found, expected);
    }

    #[test]
    fn a_window_aggregate_equals_the_aggregate_of_its_frame(
        table in table(prop_oneof![Just("NULL".to_string()), (-3i64..4).prop_map(|n| n.to_string())]),
        aggregates in prop::sample::subsequence(vec![
            "count(x)", "sum(x)", "avg(x)", "min(x)", "max(x)", "median(x)", "mode(x)",
            "any_value(x)", "count_if(x > 0)", "bool_and(x > 0)", "bool_or(x > 0)",
            "string_agg(x, ',')", "array_agg(x)", "max_by(k, x)", "min_by(k, x)", "var_pop(x)",
            "count(*) FILTER (WHERE x > 0)", "sum(x) FILTER (WHERE y > 0)",
        ], 6),
        before in 0i64..4,
        after in 0i64..3,
    ) {
        let store = DocumentStore::new();
        let close = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-9,
            _ => a == b,
        };

        let windows = [
            ("ORDER BY k".to_string(), "k <= {k}".to_string()),
            (
                format!("ORDER BY k ROWS BETWEEN {before} PRECEDING AND {after} FOLLOWING"),
                format!("k BETWEEN {{k}} - {before} AND {{k}} + {after}"),
            ),
            (String::new(), "true".to_string()),
        ];

        for (aggregate, (window, frame)) in aggregates.iter().flat_map(|a| windows.iter().map(move |w| (a, w))) {
            let rows = query(
                &store,
                &format!("{table} SELECT k, {aggregate} OVER ({window}) FROM t ORDER BY k"),
            );

            for row in rows {
                let frame = frame.replace("{k}", &row[0].to_string());
                let alone = query(&store, &format!("{table} SELECT {aggregate} FROM t WHERE {frame}"));
                prop_assert!(
                    close(&row[1], &alone[0][0]),
                    "{} OVER ({}) at k = {}: {:?}, but {:?} alone",
                    aggregate, window, row[0], row[1], alone[0][0]
                );
            }
        }
    }

    #[test]
    fn a_limit_cuts_the_fully_sorted_rows(
        table in table(cell()),
        order in prop::sample::select(vec!["x", "x DESC", "y NULLS LAST, x", "x DESC NULLS LAST, y DESC"]),
        limit in 0usize..6,
        offset in 0usize..4,
    ) {
        let store = DocumentStore::new();
        let sql = format!("{table} SELECT k, x, y FROM t ORDER BY {order}, k");
        let expected: Rows = query(&store, &sql).into_iter().skip(offset).take(limit).collect();

        prop_assert_eq!(query(&store, &format!("{sql} LIMIT {limit} OFFSET {offset}")), expected);
    }

    #[test]
    fn an_edited_store_file_equals_one_built_from_the_final_documents(
        edits in prop::collection::vec(edit(), 1..10),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.mq-db");
        DocumentStore::new().save(&path).unwrap();
        let open = || {
            let mut store = DocumentStore::open(&path).unwrap();
            store.load_all_blocks().unwrap();
            store.load_all_indexes().unwrap();
            store
        };
        let mut store = open();
        let mut files = BTreeMap::new();
        let mut logged = 0;
        store.execute_sql_mut("CREATE TABLE log (n INTEGER, note TEXT)").unwrap();

        for edit in edits {
            match edit {
                Edit::Write(file, text) => {
                    let name = format!("{file}.md");
                    store.upsert_document(Path::new(&name), &text).unwrap();
                    files.insert(name, text);
                }
                Edit::Remove(file) => {
                    let name = format!("{file}.md");
                    let removed = store.remove_document(Path::new(&name)).unwrap();
                    prop_assert_eq!(removed, files.remove(&name).is_some());
                }
                Edit::InsertRows(count) => {
                    let rows: Vec<String> = (logged..logged + count)
                        .map(|n| format!("({n}, 'a longer note {n}')"))
                        .collect();
                    store
                        .execute_sql_mut(&format!("INSERT INTO log VALUES {}", rows.join(", ")))
                        .unwrap();
                    logged += count;
                }
                Edit::Reopen => {
                    drop(store);
                    store = open();
                }
            }
        }

        let mut fresh = DocumentStore::new();
        for (name, text) in &files {
            fresh.upsert_document(Path::new(name), text).unwrap();
        }
        drop(store);
        let edited = DocumentStore::load(&path).unwrap();

        for condition in ["true", "match(b.content, 'alpha')", "b.block_type = 'heading'"] {
            let sql = format!(
                "SELECT d.path, b.pre, b.post, b.block_type, b.content, b.lang, b.depth, b.anchor \
                 FROM documents d JOIN blocks b ON b.document_id = d.id WHERE {condition} \
                 ORDER BY d.path, b.pre"
            );
            prop_assert_eq!(query(&edited, &sql), query(&fresh, &sql), "{}", condition);
        }

        let notes: Rows = (0..logged)
            .map(|n| vec![Value::Int(n as i64), Value::str(format!("a longer note {n}"))])
            .collect();
        prop_assert_eq!(query(&edited, "SELECT n, note FROM log"), notes);
        prop_assert_eq!(query(&edited, "PRAGMA integrity_check")[0][0].to_string(), "ok");
    }
}
