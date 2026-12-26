use super::*;

#[test]
fn table_row_chain_round_trip_across_multiple_appends() {
    // Regression test for the incremental INSERT path: each batch is
    // written with `append_table_rows` (mirroring multiple separate SQL
    // INSERTs), and only the very first page of the whole chain should
    // be tagged PageType::TableData; every later page, including the
    // head of each appended batch, must be PageType::Overflow or the
    // chain reader rejects it.
    let path = test_file_path("table-row-chain-append");
    cleanup(&path);

    let mut storage = Storage::create(&path).unwrap();
    storage.flush_catalog(&CatalogRef::default()).unwrap();

    let batch1 = vec![
        vec![Some("1".to_string()), Some("a".to_string())],
        vec![Some("2".to_string()), Some("b".to_string())],
    ];
    let batch2 = vec![vec![Some("3".to_string()), Some("c".to_string())]];
    let batch3 = vec![
        vec![Some("4".to_string()), Some("d".to_string())],
        vec![Some("5".to_string()), Some("e".to_string())],
    ];

    let (first_page, last_page) = storage.write_table_rows(&batch1).unwrap().unwrap();
    let last_page = storage.append_table_rows(last_page, &batch2).unwrap();
    let last_page = storage.append_table_rows(last_page, &batch3).unwrap();

    let all_rows = storage.read_table_rows(Some(first_page), 5, 2).unwrap();
    let expected: Vec<Vec<Cell>> = batch1.into_iter().chain(batch2).chain(batch3).collect();
    assert_eq!(all_rows, expected);

    // A batch large enough to span multiple pages, appended after the
    // small single-page batches above, must not corrupt either side.
    let big_batch: Vec<Vec<Cell>> = (0..10)
        .map(|i| vec![Some(i.to_string()), Some("x".repeat(PAGE_BODY_SIZE))])
        .collect();
    storage.append_table_rows(last_page, &big_batch).unwrap();

    let all_rows = storage.read_table_rows(Some(first_page), 15, 2).unwrap();
    let expected: Vec<Vec<Cell>> = expected.into_iter().chain(big_batch).collect();
    assert_eq!(all_rows, expected);

    cleanup(&path);
}

fn sample_rows(n: usize) -> Vec<Vec<Cell>> {
    (0..n)
        .map(|i| {
            vec![
                Some(i.to_string()),
                Some(format!("body-{i}-{}", "x".repeat(40))),
            ]
        })
        .collect()
}

#[test]
fn table_segments_rewrite_only_what_changed() {
    let path = test_file_path("table-segments");
    let mut storage = Storage::create(&path).unwrap();
    let mut rows = sample_rows(5000);
    let (_, segs) = storage
        .write_table_segments(&rows.clone().into(), &[])
        .unwrap();
    assert!(segs.len() > 10);
    let full = storage.num_pages();

    // Append one row: only the tail segment and the directory are written.
    rows.push(vec![Some("new".into()), Some("row".into())]);
    let before = storage.num_pages();
    let (dir2, segs2) = storage
        .write_table_segments(&rows.clone().into(), &segs)
        .unwrap();
    assert!(storage.num_pages() - before < 10, "append wrote too much");
    assert_eq!(&segs2[..segs.len() - 1], &segs[..segs.len() - 1]);
    let (read, read_segs) = storage.read_table(dir2, rows.len() as u32, 2).unwrap();
    assert_eq!(read, rows);
    assert_eq!(read_segs, segs2);

    // Change a middle row: its segment becomes dirty, the rest are reused.
    rows[2500][1] = Some("changed".into());
    let mut dirty = segs2.clone();
    let mut pos = 0;
    let hit = dirty
        .iter()
        .position(|s| {
            pos += s.len as usize;
            pos > 2500
        })
        .unwrap();
    dirty[hit].first_page = None;
    let before = storage.num_pages();
    let (dir3, segs3) = storage
        .write_table_segments(&rows.clone().into(), &dirty)
        .unwrap();
    assert!(storage.num_pages() - before < full / 4);
    assert_eq!(segs3.len(), segs2.len());

    for (i, (a, b)) in segs3.iter().zip(&segs2).enumerate() {
        assert_eq!(a == b, i != hit);
    }

    let (read, _) = storage.read_table(dir3, rows.len() as u32, 2).unwrap();
    assert_eq!(read, rows);

    // Inconsistent segment info falls back to a full, correct rewrite.
    let bogus = [RowSegment {
        first_page: Some(PageId::new(7)),
        len: 999_999,
    }];
    let (dir4, _) = storage
        .write_table_segments(&rows.clone().into(), &bogus)
        .unwrap();
    assert_eq!(
        storage.read_table(dir4, rows.len() as u32, 2).unwrap().0,
        rows
    );

    // The legacy single-chain layout still reads.
    let (first, _) = storage.write_table_rows(&rows).unwrap().unwrap();
    let (read, legacy_segs) = storage
        .read_table(Some(first), rows.len() as u32, 2)
        .unwrap();
    assert_eq!(read, rows);
    assert!(legacy_segs.is_empty());

    drop(storage);
    cleanup(&path);
}

#[test]
fn segment_truncate_marks_cut_segment_dirty() {
    let mut segs = vec![
        RowSegment {
            first_page: Some(PageId::new(3)),
            len: 4,
        },
        RowSegment {
            first_page: Some(PageId::new(9)),
            len: 4,
        },
        RowSegment {
            first_page: Some(PageId::new(12)),
            len: 4,
        },
    ];
    RowSegment::truncate(&mut segs, 6);
    assert_eq!(
        segs,
        vec![
            RowSegment {
                first_page: Some(PageId::new(3)),
                len: 4
            },
            RowSegment {
                first_page: None,
                len: 2
            },
        ]
    );
    RowSegment::truncate(&mut segs, 0);
    assert!(segs.is_empty());
}

#[test]
fn sql_dml_on_segmented_table_round_trips() {
    let path = test_file_path("segmented-dml");
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# Hello\n").unwrap();
    store.save(&path).unwrap();

    let opened = DocumentStore::open(&path).unwrap();
    let engine = crate::SqlEngine::new(&opened).unwrap();
    engine.execute("CREATE TABLE t (id TEXT, v TEXT)").unwrap();
    let values: Vec<String> = (0..3000)
        .map(|i| format!("('{i}', '{}')", "p".repeat(30)))
        .collect();
    engine
        .execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    let pages_after_load = opened.storage.lock().unwrap().as_ref().unwrap().num_pages();

    engine
        .execute("UPDATE t SET v = 'u' WHERE id = '1500'")
        .unwrap();
    let pages_after_update = opened.storage.lock().unwrap().as_ref().unwrap().num_pages();
    assert!(
        pages_after_update - pages_after_load < pages_after_load / 4,
        "UPDATE rewrote the table"
    );
    engine.execute("DELETE FROM t WHERE id = '10'").unwrap();
    engine.execute("INSERT INTO t VALUES ('x', 'y')").unwrap();
    drop(engine);
    drop(opened);

    let reopened = DocumentStore::open(&path).unwrap();
    let engine = crate::SqlEngine::new(&reopened).unwrap();
    let count = engine.execute("SELECT count(*) FROM t").unwrap();
    assert_eq!(count.text_rows()[0][0], "3000");
    let v = engine.execute("SELECT v FROM t WHERE id = '1500'").unwrap();
    assert_eq!(v.text_rows()[0][0], "u");
    assert!(
        engine
            .execute("SELECT v FROM t WHERE id = '10'")
            .unwrap()
            .text_rows()
            .is_empty()
    );
    assert_eq!(
        engine
            .execute("SELECT v FROM t WHERE id = 'x'")
            .unwrap()
            .text_rows()[0][0],
        "y"
    );
    drop(engine);
    drop(reopened);
    cleanup(&path);
}

#[test]
fn custom_table_round_trip() {
    let path = test_file_path("custom-table-round-trip");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store.add_str("# Hello\n\nWorld\n").unwrap();
    store.save(&path).unwrap();

    // Open and CREATE TABLE + INSERT
    let mut opened = DocumentStore::open(&path).unwrap();
    opened.load_all_blocks().unwrap();
    opened.load_all_indexes().unwrap();
    let engine = crate::SqlEngine::new(&opened).unwrap();
    engine
        .execute("CREATE TABLE notes (id TEXT, body TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('1', 'hello')")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('2', 'world')")
        .unwrap();
    drop(engine);
    drop(opened);

    // Re-open and verify tables persisted
    let mut reopened = DocumentStore::open(&path).unwrap();
    reopened.load_all_blocks().unwrap();
    reopened.load_all_indexes().unwrap();
    let engine2 = crate::SqlEngine::new(&reopened).unwrap();
    let out = engine2
        .execute("SELECT body FROM notes WHERE id = '1'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "hello");
    let all = engine2.execute("SELECT * FROM notes").unwrap();
    assert_eq!(all.text_rows().len(), 2);

    cleanup(&path);
}

fn dir_entry(first_page: u32, len: u32) -> Vec<u8> {
    let mut entry = first_page.to_le_bytes().to_vec();
    entry.extend_from_slice(&len.to_le_bytes());
    entry
}

/// Reads a table whose directory is built from the page of its one 2-row data segment.
fn read_with_directory(
    name: &str,
    dir: impl FnOnce(u32) -> Vec<u8>,
    num_rows: u32,
) -> Result<(), String> {
    let path = test_file_path(name);
    cleanup(&path);
    let mut storage = Storage::create(&path).unwrap();
    let (data, _) = storage.write_table_rows(&sample_rows(2)).unwrap().unwrap();
    let (dir_page, _) = storage
        .write_len_prefixed_chain(&dir(data.get()), PageType::TableDir)
        .unwrap();
    let result = storage
        .read_table(Some(dir_page), num_rows, 2)
        .map(|_| ())
        .map_err(|e| e.to_string());
    cleanup(&path);
    result
}

#[test]
fn a_segment_directory_is_read_back_entry_by_entry() {
    let result = read_with_directory("segdir-ok", |p| dir_entry(p, 2), 2);
    assert_eq!(result, Ok(()));
}

#[test]
fn a_segment_directory_that_is_not_whole_entries_is_rejected() {
    let result = read_with_directory(
        "segdir-length",
        |p| {
            let mut dir = dir_entry(p, 2);
            dir.push(0);
            dir
        },
        2,
    );
    assert!(result.unwrap_err().contains("directory length"));
}

#[rstest]
#[case::no_page(true, 2, 2)]
#[case::empty_segment(false, 0, 2)]
#[case::more_rows_than_the_table_has(false, 3, 2)]
fn a_bad_segment_directory_entry_is_rejected(
    #[case] no_page: bool,
    #[case] len: u32,
    #[case] num_rows: u32,
) {
    let name = format!("segdir-entry-{no_page}-{len}-{num_rows}");
    let result = read_with_directory(
        &name,
        |p| dir_entry(if no_page { 0 } else { p }, len),
        num_rows,
    );
    assert!(result.unwrap_err().contains("directory entry"));
}

#[test]
fn segments_that_hold_fewer_rows_than_the_table_are_rejected() {
    let result = read_with_directory("segdir-count", |p| dir_entry(p, 2), 3);
    assert!(result.unwrap_err().contains("row count mismatch"));
}
