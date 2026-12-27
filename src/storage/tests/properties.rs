//! Properties of the persisted formats: what is written reads back, and no input
//! makes a decoder panic.

use proptest::prelude::*;

use super::*;
use crate::storage::{
    Slot, Superblock,
    catalog::{CatalogData, CatalogRef},
    page::{
        PAGE_BODY_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, PageId, PageType, make_page,
        parse_page_header, verify_checksum,
    },
    testutil::{arb_catalog, arb_page_id, arb_page_link, arb_superblock},
};

fn as_ref(data: &CatalogData) -> CatalogRef<'_> {
    CatalogRef {
        entries: &data.entries,
        custom_tables: &data.custom_tables,
        content_hashes: &data.content_hashes,
        views: &data.views,
        tokenizer: data.tokenizer,
        vector_indexes: &data.vector_indexes,
        next_document_id: data.next_document_id,
    }
}

fn arb_page_type() -> impl Strategy<Value = PageType> {
    prop::sample::select(vec![
        PageType::Free,
        PageType::Catalog,
        PageType::BlockData,
        PageType::Overflow,
        PageType::Index,
        PageType::TableData,
        PageType::TableDir,
    ])
}

fn arb_page_image() -> impl Strategy<Value = [u8; PAGE_SIZE]> {
    prop::collection::vec(any::<u8>(), PAGE_SIZE)
        .prop_map(|bytes| <[u8; PAGE_SIZE]>::try_from(bytes).expect("PAGE_SIZE bytes"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Whatever the catalog holds, a committed store hands it back unchanged, in the
    /// inline layout and, past 64 documents, the segmented one.
    #[test]
    fn a_catalog_survives_commit_and_reopen(catalog in arb_catalog()) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.mq-db");
        let mut storage = Storage::create(&path).unwrap();
        storage.flush_catalog(&as_ref(&catalog)).unwrap();
        drop(storage);

        let got = Storage::open_read_only(&path).unwrap().load_catalog().unwrap();

        prop_assert_eq!(&got.entries, &catalog.entries);
        prop_assert_eq!(&got.custom_tables, &catalog.custom_tables);
        prop_assert_eq!(&got.views, &catalog.views);
        prop_assert_eq!(got.tokenizer, catalog.tokenizer);
        prop_assert_eq!(&got.vector_indexes, &catalog.vector_indexes);
        // The segmented layout files each hash with its document, so the order differs.
        let mut want = catalog.content_hashes.clone();
        let mut have = got.content_hashes.clone();
        want.sort_unstable();
        have.sort_unstable();
        prop_assert_eq!(have, want);
    }

    /// A second commit replaces the first: nothing of the old catalog leaks through.
    #[test]
    fn a_later_commit_replaces_the_catalog(first in arb_catalog(), second in arb_catalog()) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.mq-db");
        let mut storage = Storage::create(&path).unwrap();
        storage.flush_catalog(&as_ref(&first)).unwrap();
        storage.flush_catalog(&as_ref(&second)).unwrap();
        drop(storage);

        let got = Storage::open_read_only(&path).unwrap().load_catalog().unwrap();
        prop_assert_eq!(&got.entries, &second.entries);
        prop_assert_eq!(&got.custom_tables, &second.custom_tables);
        prop_assert_eq!(&got.views, &second.views);
    }

    #[test]
    fn a_superblock_decodes_only_in_its_own_slot(sb in arb_superblock()) {
        for slot in Slot::BOTH {
            let page = sb.encode(slot);
            prop_assert_eq!(Superblock::decode(slot, &page, sb.committed_pages), Some(sb));
            let other = Slot::BOTH[1 - slot.index()];
            prop_assert_eq!(Superblock::decode(other, &page, sb.committed_pages), None);
        }
    }

    /// A superblock claiming more pages than the file holds is not trusted.
    #[test]
    fn a_superblock_past_the_end_of_the_file_is_rejected(sb in arb_superblock()) {
        let page = sb.encode(Slot::A);
        prop_assert_eq!(Superblock::decode(Slot::A, &page, sb.committed_pages - 1), None);
    }

    #[test]
    fn consecutive_generations_alternate_slots(generation in 1u64..u64::MAX) {
        prop_assert_ne!(
            Slot::for_generation(Generation::new(generation)),
            Slot::for_generation(Generation::new(generation + 1))
        );
    }

    #[test]
    fn only_the_two_superblock_pages_are_slots(page in arb_page_id()) {
        match Slot::from_page(page) {
            Some(slot) => {
                prop_assert_eq!(slot.page(), page);
                prop_assert!(page == Slot::A.page() || page == Slot::B.page());
            }
            None => prop_assert!(page != Slot::A.page() && page != Slot::B.page()),
        }
    }

    #[test]
    fn superblock_decoding_never_panics(page in arb_page_image(), physical in any::<u32>()) {
        for slot in Slot::BOTH {
            let _ = Superblock::decode(slot, &page, physical);
        }
    }

    #[test]
    fn a_page_reads_back_what_make_page_wrote(
        page_type in arb_page_type(),
        id in arb_page_id(),
        next in arb_page_link(),
        body in prop::collection::vec(any::<u8>(), 0..PAGE_BODY_SIZE),
    ) {
        let page = make_page(page_type, id, next, &body);
        let header = parse_page_header(&page);
        prop_assert_eq!(header.page_type, page_type);
        prop_assert_eq!(header.page_id, id);
        prop_assert_eq!(header.next_page, next);
        prop_assert!(verify_checksum(&page));
        prop_assert_eq!(&page[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + body.len()], &body[..]);
    }

    /// Changing any single byte of a page, header or body, fails its checksum.
    #[test]
    fn damage_to_one_byte_is_detected(
        body in prop::collection::vec(any::<u8>(), 0..PAGE_BODY_SIZE),
        at in 0usize..PAGE_SIZE,
        flip in 1u8..=255,
    ) {
        let mut page = make_page(PageType::BlockData, PageId::new(5), None, &body);
        page[at] ^= flip;
        prop_assert!(!verify_checksum(&page));
    }

    #[test]
    fn a_page_link_round_trips_through_its_stored_form(link in arb_page_link()) {
        prop_assert_eq!(PageId::link(PageId::raw_link(link)), link);
    }
}

#[test]
fn slots_map_to_pages_and_back() {
    for slot in Slot::BOTH {
        assert_eq!(Slot::from_page(slot.page()), Some(slot));
        assert_eq!(Slot::BOTH[slot.index()], slot);
    }

    assert_eq!(Slot::for_generation(Generation::FIRST), Slot::A);
    assert_eq!(Slot::for_generation(Generation::new(2)), Slot::B);
}

#[test]
fn a_page_written_after_it_was_read_ahead_reads_back_new() {
    let dir = tempfile::tempdir().unwrap();
    let mut file = PageFile::create(&dir.path().join("p")).unwrap();
    let page = |id, body: &[u8]| make_page(PageType::BlockData, id, None, body);
    let ids: Vec<PageId> = (0..8)
        .map(|_| {
            let id = PageId::new(file.num_pages);
            file.append_page(&page(id, b"old")).unwrap()
        })
        .filter(|id| id.is_data_page())
        .collect();

    // The second read is sequential, so it buffers the third page too.
    for &id in &ids[..2] {
        file.read_page(id).unwrap();
    }

    file.write_page(ids[2], &page(ids[2], b"new")).unwrap();

    assert_eq!(file.read_page(ids[2]).unwrap(), page(ids[2], b"new"));
}
