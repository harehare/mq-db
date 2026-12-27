use crate::store::*;

#[test]
fn set_tokenizer_rejects_non_empty_store() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nHello\n").unwrap();
    let err = store.set_tokenizer(TokenizerKind::Trigram).unwrap_err();
    assert!(err.to_string().contains("cannot change tokenizer"));
}

#[test]
fn save_then_open_round_trips_tokenizer_kind() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.set_tokenizer(TokenizerKind::Trigram).unwrap();
    store.add_str("# 日記\n\n今日は良い天気です\n").unwrap();
    store.save(&db_path).unwrap();

    let opened = DocumentStore::open(&db_path).unwrap();
    assert_eq!(opened.tokenizer(), TokenizerKind::Trigram);

    let loaded = DocumentStore::load(&db_path).unwrap();
    assert_eq!(loaded.tokenizer(), TokenizerKind::Trigram);
}
