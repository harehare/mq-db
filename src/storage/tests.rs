mod codec;
mod golden;
mod migration;
mod properties;
mod records;
mod recovery;
mod round_trip;
mod tables;

use std::path::Path;

use super::testutil::{cleanup, test_file_path};
use crate::storage::*;
use rstest::rstest;

use crate::{
    DocumentStore,
    block::{BlockType, Properties, PropertyValue, Span},
    document::{Document, ZoneMaps},
    storage::{
        catalog::CatalogEntry,
        codec::{decode_block, decode_zone_map, encode_block, encode_zone_map},
    },
};

fn sample_block(block_type: BlockType, id: u32) -> Block {
    let mut properties = Properties::new();
    properties.set("name", format!("block-{id}"));
    properties.set("count", i64::from(id));
    properties.set("score", PropertyValue::Float(1.5f64 + f64::from(id)));
    properties.set("flag", id.is_multiple_of(2));
    properties.set(
        "items",
        PropertyValue::Array(vec![
            PropertyValue::Null,
            PropertyValue::String("value".to_string()),
            PropertyValue::Int(-3),
            PropertyValue::Float(2.25),
            PropertyValue::Bool(true),
            PropertyValue::Array(vec![PropertyValue::String("nested".to_string())]),
        ]),
    );

    Block {
        id: crate::block::BlockId::new(id),
        document_id: crate::block::DocumentId::new(7),
        block_type,
        content: format!("content-{id}").into(),
        span: Some(Span {
            start_line: 1,
            start_col: 2,
            end_line: 3,
            end_col: 4,
        }),
        pre: id * 2,
        post: id * 2 + 1,
        properties,
    }
}

/// Patches a saved file's header version field down to `version` and
/// recomputes the header checksum, so the file is otherwise well-formed,
/// isolating the version check for the tests below.
pub(crate) fn patch_version(path: &Path, version: u32) {
    use crate::storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE, compute_checksum};

    let mut bytes = std::fs::read(path).unwrap();
    let version_offset = PAGE_HEADER_SIZE + 4;
    bytes[version_offset..version_offset + 4].copy_from_slice(&version.to_le_bytes());

    let mut page = [0u8; PAGE_SIZE];
    page.copy_from_slice(&bytes[0..PAGE_SIZE]);
    let checksum = compute_checksum(&page);
    bytes[4..8].copy_from_slice(&checksum.to_le_bytes());

    std::fs::write(path, &bytes).unwrap();
}
