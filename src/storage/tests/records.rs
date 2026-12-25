use super::*;
use crate::storage::page::{PAGE_BODY_SIZE, PageId};
use crate::storage::record::BlobRef;
use proptest::prelude::*;

fn bytes(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

fn read(storage: &mut Storage, at: BlobRef) -> Result<Vec<u8>, MqdbError> {
    let BlobRef::Packed { page, offset, len } = at else {
        panic!("a new store packs its records");
    };
    storage.read_packed(page, offset, len)
}

/// Writes records of these lengths, reading each back before and after the commit.
fn round_trip(name: &str, lengths: &[usize]) {
    let path = test_file_path(name);
    cleanup(&path);
    let mut storage = Storage::create(&path).unwrap();
    let records: Vec<(Vec<u8>, BlobRef)> = lengths
        .iter()
        .enumerate()
        .map(|(i, &len)| {
            let data = bytes(len, i);
            let at = storage.write_packed(&data).unwrap();
            assert_eq!(read(&mut storage, at).unwrap(), data, "before commit");
            (data, at)
        })
        .collect();

    storage.flush_catalog(&CatalogRef::default()).unwrap();
    drop(storage);
    let mut storage = Storage::open_read_only(&path).unwrap();

    for (data, at) in &records {
        assert_eq!(&read(&mut storage, *at).unwrap(), data);
    }

    cleanup(&path);
}

#[test]
fn records_around_the_page_size_round_trip() {
    let b = PAGE_BODY_SIZE;
    round_trip(
        "records-edges",
        &[0, 1, b - 1, 0, 1, b, b, 1, b + 1, 3 * b, 0, 5],
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn records_of_any_length_round_trip(
        lengths in prop::collection::vec(
            prop_oneof![0usize..600, 0usize..3 * PAGE_BODY_SIZE],
            1..20,
        )
    ) {
        round_trip("records-any", &lengths);
    }
}

#[test]
fn small_records_share_a_page() {
    let path = test_file_path("records-share");
    cleanup(&path);
    let mut storage = Storage::create(&path).unwrap();
    let pages = storage.num_pages();

    for i in 0..10 {
        storage.write_packed(&bytes(100, i)).unwrap();
    }

    assert_eq!(storage.num_pages(), pages + 1);
    cleanup(&path);
}

#[test]
fn a_committed_page_is_not_added_to() {
    let path = test_file_path("records-sealed");
    cleanup(&path);
    let mut storage = Storage::create(&path).unwrap();
    let first = storage.write_packed(b"one").unwrap();
    storage.flush_catalog(&CatalogRef::default()).unwrap();
    let second = storage.write_packed(b"two").unwrap();
    assert_ne!(first.first_page(), second.first_page());
    cleanup(&path);
}

#[test]
fn a_location_that_does_not_fit_the_store_is_an_error() {
    let path = test_file_path("records-bad-ref");
    cleanup(&path);
    let mut storage = Storage::create(&path).unwrap();
    let at = storage.write_packed(b"abc").unwrap();
    storage.flush_catalog(&CatalogRef::default()).unwrap();
    let page = at.first_page();

    for (page, offset, len) in [
        (page, PAGE_BODY_SIZE as u16, 1),
        (page, u16::MAX, 1),
        (page, 0, u32::MAX),
        // Runs past the last page of the chain.
        (page, 0, PAGE_BODY_SIZE as u32 + 1),
        // Not a record page.
        (PageId::new(1), 0, 1),
        (PageId::new(10_000), 0, 1),
    ] {
        assert!(
            storage.read_packed(page, offset, len).is_err(),
            "page {page} offset {offset} len {len}"
        );
    }

    cleanup(&path);
}
