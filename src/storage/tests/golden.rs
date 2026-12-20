//! The bytes of each stored structure, pinned for a fixed input.
//!
//! A change here is a change to the file format: it makes existing stores
//! unreadable by the new build, or new stores unreadable by the old one. Bump
//! `FormatVersion` (and add a migration) instead of editing an expected value.

use super::*;
use crate::{
    document::ZoneMaps,
    storage::{
        Slot, Superblock,
        codec::{encode_table_rows, encode_zone_map},
        page::{PAGE_TYPE_BLOCK_DATA, PageFile, PageId, make_page, parse_page_header},
    },
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn page(n: u32) -> PageId {
    PageId::new(n)
}

#[test]
fn block() {
    let block = sample_block(BlockType::Heading, 1);
    assert_eq!(
        hex(&encode_block(&block)),
        "0100000007000000000200000003000000010100000002000000030000000400000009000000636f6e74656e742d31050005636f756e7402010000000000000004666c61670400056974656d7305060000010500000076616c756502fdffffffffffffff030000000000000240040105010001060000006e6573746564046e616d650107000000626c6f636b2d310573636f7265030000000000000440"
    );
}

#[test]
fn zone_map() {
    let zone_maps = ZoneMaps {
        max_heading_depth: 2,
        heading_slugs: ["intro".to_string(), "usage".to_string()].into(),
        heading_contents: ["Intro".to_string()].into(),
        code_languages: ["rust".to_string()].into(),
        frontmatter_keys: ["title".to_string(), "tags".to_string()].into(),
        title: Some("Demo".to_string()),
        tags: vec!["db".to_string(), "rust".to_string()],
        frontmatter: vec![
            ("count".to_string(), PropertyValue::Int(-3)),
            ("draft".to_string(), PropertyValue::Bool(true)),
        ],
    };
    assert_eq!(
        hex(&encode_zone_map(&zone_maps)),
        "0202000500696e74726f0500757361676501000500496e74726f0100040072757374020004007461677305007469746c6501040044656d6f02000200646204007275737402000500636f756e7402fdffffffffffffff050064726166740401"
    );
}

#[test]
fn table_rows() {
    let rows = vec![
        vec![Some("a".to_string()), None],
        vec![Some(String::new()), Some("héllo".to_string())],
    ];
    assert_eq!(
        hex(&encode_table_rows(&rows)),
        "0100000061ffffffff000000000600000068c3a96c6c6f"
    );
}

#[test]
fn page_header_and_body() {
    let image = make_page(PAGE_TYPE_BLOCK_DATA, page(9), Some(page(10)), b"body");
    assert_eq!(
        hex(&image[..24]),
        "03000000c4010000090000000a000000626f647900000000"
    );
    let header = parse_page_header(&image);
    assert_eq!(
        (header.page_id, header.next_page),
        (page(9), Some(page(10)))
    );
}

#[test]
fn superblock() {
    let sb = Superblock {
        generation: Generation::new(5),
        catalog_root: page(7),
        committed_pages: 12,
    };
    let image = sb.encode(Slot::for_generation(Generation::new(5)));
    assert_eq!(
        hex(&image[..36]),
        "080000005401000001000000000000004253514d0500000000000000070000000c000000"
    );
}

#[test]
fn file_header() {
    let path = test_file_path("golden-header");
    cleanup(&path);
    drop(PageFile::create(&path).unwrap());
    let bytes = std::fs::read(&path).unwrap();
    // The checksum (bytes 4..8) covers the random page-layout id, so it varies.
    assert_eq!(hex(&bytes[..4]), "01000000");
    assert_eq!(
        hex(&bytes[8..36]),
        "00000000000000004244514d09000000002000000100000001000000"
    );
    let image: [u8; crate::storage::page::PAGE_SIZE] =
        bytes[..crate::storage::page::PAGE_SIZE].try_into().unwrap();
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
        crate::storage::page::compute_checksum(&image)
    );
    cleanup(&path);
}

/// Commit records written before the type was told apart from a table directory
/// keep opening; nothing writes that type any more.
#[test]
fn a_superblock_with_the_legacy_page_type_still_decodes() {
    use crate::storage::page::{
        PAGE_HEADER_SIZE, PAGE_TYPE_INDEX, PAGE_TYPE_LEGACY_SUPERBLOCK, PAGE_TYPE_SUPERBLOCK,
        PAGE_TYPE_TABLE_DIR,
    };
    let sb = Superblock {
        generation: Generation::FIRST,
        catalog_root: page(3),
        committed_pages: 4,
    };
    let current = sb.encode(Slot::A);
    let body = &current[PAGE_HEADER_SIZE..];
    let legacy = make_page(PAGE_TYPE_LEGACY_SUPERBLOCK, Slot::A.page(), None, body);
    assert_eq!(Superblock::decode(Slot::A, &legacy, 4), Some(sb));
    assert_eq!(Superblock::decode(Slot::A, &current, 4), Some(sb));
    assert_eq!(
        parse_page_header(&current).page_type,
        PAGE_TYPE_SUPERBLOCK,
        "new commits are written with the distinct type"
    );
    assert_ne!(PAGE_TYPE_SUPERBLOCK, PAGE_TYPE_TABLE_DIR);

    // Any other type in a slot is not a commit record.
    let other = make_page(PAGE_TYPE_INDEX, Slot::A.page(), None, body);
    assert_eq!(Superblock::decode(Slot::A, &other, 4), None);
}
