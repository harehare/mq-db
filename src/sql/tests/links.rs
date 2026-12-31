use super::*;

fn targets(store: &DocumentStore) -> Vec<String> {
    SqlEngine::new(store)
        .unwrap()
        .execute(
            "SELECT url, target_document_id, target_anchor FROM links \
             ORDER BY document_id, block_id",
        )
        .unwrap()
        .text_rows()
        .iter()
        .map(|r| r.join(" "))
        .collect()
}

#[test]
fn links_resolve_to_indexed_documents_and_headings() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("docs/api")).unwrap();
    let index = dir.path().join("docs/index.md");
    let auth = dir.path().join("docs/api/my auth.md");
    std::fs::write(
        &index,
        "# Home\n\n[a](api/my%20auth.md) [b](./api/my%20auth.md#request-a-token) \
         [c](#home) [d](missing.md) [e](api/my%20auth.md#nope) [f](https://example.com/x.md) \
         [g](mailto:a@example.com) [h](/abs.md) [i][ref]\n\n[ref]: api/my%20auth.md#whats-new-1\n",
    )
    .unwrap();
    std::fs::write(
        &auth,
        "# Auth\n\n## Request a token\n\n## What's new?\n\n## What's new?\n\n[up](../index.md)\n",
    )
    .unwrap();
    let mut store = DocumentStore::new();
    store.add_file(&index).unwrap();
    store.add_file(&auth).unwrap();

    assert_eq!(
        targets(&store),
        [
            "api/my%20auth.md 1 NULL",
            "./api/my%20auth.md#request-a-token 1 auth/request-a-token",
            "#home 0 home",
            "missing.md NULL NULL",
            "api/my%20auth.md#nope 1 NULL",
            "https://example.com/x.md NULL NULL",
            "mailto:a@example.com NULL NULL",
            "/abs.md NULL NULL",
            "ref 1 auth/what-s-new--2",
            "../index.md 0 NULL",
        ]
    );
}

#[test]
fn links_of_an_in_memory_document_resolve_only_within_it() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Title\n\n[self](#title) [other](other.md)\n")
        .unwrap();

    assert_eq!(targets(&store), ["#title 0 title", "other.md NULL NULL"]);
}

#[test]
fn a_document_added_later_is_linked_to() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("[next](b.md)", Some("docs/a.md".into()))
        .unwrap();

    assert_eq!(targets(&store), ["b.md NULL NULL"]);

    store
        .add_str_with_path("# b", Some("docs/b.md".into()))
        .unwrap();

    assert_eq!(targets(&store), ["b.md 1 NULL"]);
}
