use std::collections::HashSet;
use std::sync::Arc;

use crate::{
    block::{Block, BlockId, BlockType, DocumentId, Properties, PropertyValue, Span},
    document::ZoneMaps,
    error::MqdbError,
    storage::wire::{Decoder, PutBytes, usize_from_u32},
};

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

fn nested_too_deeply() -> MqdbError {
    invalid_data(format!(
        "a property nests more than {MAX_ARRAY_DEPTH} arrays"
    ))
}

fn too_big(field: &str) -> MqdbError {
    invalid_data(format!("{field} is too large to store"))
}

const MAX_ARRAY_DEPTH: usize = 1024;

fn check_property_value(value: &PropertyValue) -> Result<(), MqdbError> {
    check_property_value_at(value, 0)
}

fn check_property_value_at(value: &PropertyValue, depth: usize) -> Result<(), MqdbError> {
    match value {
        PropertyValue::String(s) if u32::try_from(s.len()).is_err() => {
            Err(too_big("property string"))
        }
        PropertyValue::Array(values) => {
            if u16::try_from(values.len()).is_err() {
                return Err(too_big("property array"));
            }

            if depth == MAX_ARRAY_DEPTH {
                return Err(nested_too_deeply());
            }

            values
                .iter()
                .try_for_each(|v| check_property_value_at(v, depth + 1))
        }
        PropertyValue::String(_)
        | PropertyValue::Int(_)
        | PropertyValue::Float(_)
        | PropertyValue::Bool(_)
        | PropertyValue::Null => Ok(()),
    }
}

/// Rejects a block the encoder cannot represent, so callers get an error
/// instead of the encoder's panic.
pub fn check_block_encodable(block: &Block) -> Result<(), MqdbError> {
    if u32::try_from(block.content.len()).is_err() {
        return Err(too_big("block content"));
    }

    if let Some(s) = &block.span
        && [s.start_line, s.start_col, s.end_line, s.end_col]
            .iter()
            .any(|v| u32::try_from(*v).is_err())
    {
        return Err(too_big("block span"));
    }
    let props: Vec<_> = block.properties.iter().collect();

    if u16::try_from(props.len()).is_err() {
        return Err(too_big("block property count"));
    }

    for (key, value) in props {
        if u8::try_from(key.len()).is_err() {
            return Err(too_big("property key"));
        }

        check_property_value(value)?;
    }

    Ok(())
}

/// Same as [`check_block_encodable`] for a document's zone maps.
pub fn check_zone_map_encodable(zm: &ZoneMaps) -> Result<(), MqdbError> {
    let fits = |s: &str| u16::try_from(s.len()).is_ok();

    for (count, what) in [
        (zm.heading_slugs.len(), "distinct heading slugs"),
        (zm.heading_contents.len(), "distinct headings"),
        (zm.code_languages.len(), "code languages"),
        (zm.frontmatter_keys.len(), "frontmatter keys"),
        (zm.tags.len(), "tags"),
        (zm.frontmatter.len(), "frontmatter entries"),
    ] {
        if u16::try_from(count).is_err() {
            return Err(invalid_data(format!(
                "a document can store at most {} {what}, found {count}",
                u16::MAX
            )));
        }
    }

    let ok = zm.heading_slugs.iter().all(|s| fits(s))
        && zm.heading_contents.iter().all(|s| fits(s))
        && zm.code_languages.iter().all(|s| fits(s))
        && zm.frontmatter_keys.iter().all(|s| fits(s))
        && zm.tags.iter().all(|s| fits(s))
        && zm.title.as_deref().is_none_or(fits);
    if !ok {
        return Err(too_big("document metadata"));
    }

    for (key, value) in &zm.frontmatter {
        if !fits(key) {
            return Err(too_big("frontmatter key"));
        }

        check_property_value(value)?;
    }

    Ok(())
}

fn read_cell(decoder: &mut Decoder<'_>) -> Result<Cell, MqdbError> {
    let len = decoder.read_u32()?;

    if len == NULL_CELL_LEN {
        return Ok(None);
    }

    let bytes = decoder.read_bytes(usize_from_u32(len, "string length")?)?;
    std::str::from_utf8(bytes)
        .map(|text| Some(text.into()))
        .map_err(|e| invalid_data(format!("invalid UTF-8 string: {e}")))
}

/// The `block_type` byte of an encoded block; values are part of the format.
fn encode_block_type(block_type: &BlockType) -> u8 {
    match block_type {
        BlockType::Heading => 0,
        BlockType::Paragraph => 1,
        BlockType::Code => 2,
        BlockType::List => 3,
        BlockType::TableCell => 4,
        BlockType::TableRow => 5,
        BlockType::TableAlign => 6,
        BlockType::Blockquote => 7,
        BlockType::HorizontalRule => 8,
        BlockType::Html => 9,
        BlockType::Yaml => 10,
        BlockType::Toml => 11,
        BlockType::Math => 12,
        BlockType::Definition => 13,
        BlockType::Footnote => 14,
    }
}

fn decode_block_type(value: u8) -> Result<BlockType, MqdbError> {
    match value {
        0 => Ok(BlockType::Heading),
        1 => Ok(BlockType::Paragraph),
        2 => Ok(BlockType::Code),
        3 => Ok(BlockType::List),
        4 => Ok(BlockType::TableCell),
        5 => Ok(BlockType::TableRow),
        6 => Ok(BlockType::TableAlign),
        7 => Ok(BlockType::Blockquote),
        8 => Ok(BlockType::HorizontalRule),
        9 => Ok(BlockType::Html),
        10 => Ok(BlockType::Yaml),
        11 => Ok(BlockType::Toml),
        12 => Ok(BlockType::Math),
        13 => Ok(BlockType::Definition),
        14 => Ok(BlockType::Footnote),
        _ => Err(invalid_data(format!("unknown block type tag: {value}"))),
    }
}

/// Tag byte that starts an encoded [`PropertyValue`].
#[derive(Clone, Copy)]
#[repr(u8)]
enum PropTag {
    Null = 0x00,
    String = 0x01,
    Int = 0x02,
    Float = 0x03,
    Bool = 0x04,
    Array = 0x05,
}

impl TryFrom<u8> for PropTag {
    type Error = u8;

    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0x00 => Ok(Self::Null),
            0x01 => Ok(Self::String),
            0x02 => Ok(Self::Int),
            0x03 => Ok(Self::Float),
            0x04 => Ok(Self::Bool),
            0x05 => Ok(Self::Array),
            other => Err(other),
        }
    }
}

/// ```text
/// tag u8, then by tag:
///   NULL   (0x00)  nothing
///   STRING (0x01)  len u32 | utf-8
///   INT    (0x02)  i64
///   FLOAT  (0x03)  f64
///   BOOL   (0x04)  0 | 1
///   ARRAY  (0x05)  count u16 | count x property value
/// ```
fn encode_property_value(value: &PropertyValue, out: &mut Vec<u8>) {
    match value {
        PropertyValue::Null => out.put_u8(PropTag::Null as u8),
        PropertyValue::String(s) => {
            out.put_u8(PropTag::String as u8);
            out.put_str_u32(s, "string length");
        }
        PropertyValue::Int(i) => {
            out.put_u8(PropTag::Int as u8);
            out.put_i64(*i);
        }
        PropertyValue::Float(f) => {
            out.put_u8(PropTag::Float as u8);
            out.put_f64(*f);
        }
        PropertyValue::Bool(b) => {
            out.put_u8(PropTag::Bool as u8);
            out.put_bool(*b);
        }
        PropertyValue::Array(values) => {
            out.put_u8(PropTag::Array as u8);
            out.put_len_u16(values.len(), "array length");

            for value in values {
                encode_property_value(value, out);
            }
        }
    }
}

fn decode_property_value(decoder: &mut Decoder<'_>) -> Result<PropertyValue, MqdbError> {
    let mut open: Vec<(Vec<PropertyValue>, u16)> = Vec::new();

    loop {
        let tag = decoder.read_u8()?;
        let mut value = match PropTag::try_from(tag)
            .map_err(|t| invalid_data(format!("unknown property value tag: {t}")))?
        {
            PropTag::Null => PropertyValue::Null,
            PropTag::String => PropertyValue::String(decoder.read_str_u32()?),
            PropTag::Int => PropertyValue::Int(decoder.read_i64()?),
            PropTag::Float => PropertyValue::Float(decoder.read_f64()?),
            PropTag::Bool => match decoder.read_u8()? {
                0 => PropertyValue::Bool(false),
                1 => PropertyValue::Bool(true),
                value => return Err(invalid_data(format!("invalid bool tag: {value}"))),
            },
            PropTag::Array => {
                if open.len() == MAX_ARRAY_DEPTH {
                    return Err(nested_too_deeply());
                }

                let count = decoder.read_u16()?;

                if count > 0 {
                    open.push((Vec::with_capacity(usize::from(count.min(64))), count));
                    continue;
                }

                PropertyValue::Array(Vec::new())
            }
        };

        loop {
            let Some((values, missing)) = open.last_mut() else {
                return Ok(value);
            };
            values.push(value);
            *missing -= 1;

            if *missing > 0 {
                break;
            }

            value = PropertyValue::Array(std::mem::take(values));
            open.pop();
        }
    }
}

fn sorted_strings(set: &HashSet<String>) -> Vec<&str> {
    let mut values: Vec<&str> = set.iter().map(String::as_str).collect();
    values.sort_unstable();
    values
}

/// ```text
/// id u32 | document_id u32 | block_type u8 | pre u32 | post u32
/// span:       0 | 1 start_line u32 start_col u32 end_line u32 end_col u32
/// content:    len u32 | utf-8
/// properties: count u16 | count x (key: len u8 | utf-8, value: property value),
///             sorted by key
/// ```
pub fn encode_block(block: &Block) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_u32(block.id.get());
    out.put_u32(block.document_id.get());
    out.put_u8(encode_block_type(&block.block_type));
    out.put_u32(block.pre);
    out.put_u32(block.post);

    match &block.span {
        Some(span) => {
            out.put_bool(true);
            out.put_len_u32(span.start_line, "span.start_line");
            out.put_len_u32(span.start_col, "span.start_col");
            out.put_len_u32(span.end_line, "span.end_line");
            out.put_len_u32(span.end_col, "span.end_col");
        }
        None => out.put_bool(false),
    }

    out.put_str_u32(&block.content, "content length");

    let mut properties: Vec<(&String, &PropertyValue)> = block.properties.iter().collect();
    properties.sort_unstable_by_key(|(left, _)| *left);

    out.put_len_u16(properties.len(), "property count");

    for (key, value) in properties {
        out.put_str_u8(key, "property key length");
        encode_property_value(value, &mut out);
    }

    out
}

pub fn decode_block(data: &[u8]) -> Result<(Block, usize), MqdbError> {
    let mut decoder = Decoder::new(data);

    let id = BlockId::new(decoder.read_u32()?);
    let document_id = DocumentId::new(decoder.read_u32()?);
    let block_type = decode_block_type(decoder.read_u8()?)?;
    let pre = decoder.read_u32()?;
    let post = decoder.read_u32()?;
    let span = match decoder.read_u8()? {
        0 => None,
        1 => Some(Span {
            start_line: usize_from_u32(decoder.read_u32()?, "span.start_line")?,
            start_col: usize_from_u32(decoder.read_u32()?, "span.start_col")?,
            end_line: usize_from_u32(decoder.read_u32()?, "span.end_line")?,
            end_col: usize_from_u32(decoder.read_u32()?, "span.end_col")?,
        }),
        value => return Err(invalid_data(format!("invalid span presence tag: {value}"))),
    };

    let content = decoder.read_text_u32()?.into();

    let prop_count = usize::from(decoder.read_u16()?);
    let mut properties = Properties::new();

    for _ in 0..prop_count {
        let key = decoder.read_str_u8()?;
        let value = decode_property_value(&mut decoder)?;
        properties.set(key, value);
    }

    Ok((
        Block {
            id,
            document_id,
            block_type,
            content,
            span,
            pre,
            post,
            properties,
        },
        decoder.position(),
    ))
}

/// The size of an encoded block without span, content or properties:
/// id | document_id | block_type | pre | post | span tag | content len | property count
const MIN_BLOCK_LEN: usize = 4 + 4 + 1 + 4 + 4 + 1 + 4 + 2;

/// Decodes `count` blocks stored back to back.
pub fn decode_blocks(data: &[u8], count: u32) -> Result<Vec<Block>, MqdbError> {
    // Checked before reserving: the count comes from disk.
    if count as usize > data.len() / MIN_BLOCK_LEN {
        return Err(invalid_data("more blocks than the stored data can hold"));
    }

    let mut blocks = Vec::with_capacity(count as usize);
    let mut rest = data;

    for _ in 0..count {
        let (block, consumed) = decode_block(rest)?;
        rest = &rest[consumed..];
        blocks.push(block);
    }

    Ok(blocks)
}

/// A stored table cell; `None` is SQL NULL.
pub type Cell = Option<Arc<str>>;

/// Length prefix that marks a NULL cell; no text cell can be that long.
const NULL_CELL_LEN: u32 = u32::MAX;
/// Width of a cell's length prefix.
const CELL_PREFIX_LEN: usize = 4;

/// Rows back to back, each cell `len u32 | utf-8`, or `len = 0xFFFF_FFFF` for NULL
/// ([`NULL_CELL_LEN`]) with no bytes after it. No row or column counts are stored;
/// decoding needs them from the catalog.
pub fn encode_table_rows(rows: impl IntoIterator<Item = impl AsRef<[Cell]>>) -> Vec<u8> {
    let mut out = Vec::new();

    for row in rows {
        for cell in row.as_ref() {
            match cell {
                Some(text) => out.put_str_u32(text, "cell length"),
                None => out.put_u32(NULL_CELL_LEN),
            }
        }
    }

    out
}

pub fn decode_table_rows(
    data: &[u8],
    num_rows: usize,
    num_cols: usize,
) -> Result<Vec<Vec<Cell>>, MqdbError> {
    // Counts come from disk: never reserve more than the data could hold.
    let row_len = num_cols.saturating_mul(CELL_PREFIX_LEN);
    if num_rows > 0 && data.len().checked_div(row_len).is_none_or(|n| n < num_rows) {
        return Err(invalid_data("more rows than the stored data can hold"));
    }

    let mut decoder = Decoder::new(data);
    let mut rows = Vec::with_capacity(num_rows);

    for _ in 0..num_rows {
        let mut row = Vec::with_capacity(num_cols);

        for _ in 0..num_cols {
            row.push(read_cell(&mut decoder)?);
        }

        rows.push(row);
    }

    Ok(rows)
}

/// ```text
/// max_heading_depth u8
/// heading_slugs, heading_contents, code_languages, frontmatter_keys:
///             each count u16 | count x (len u16 | utf-8), sorted
/// title:      0 | 1 len u16 | utf-8
/// tags:       count u16 | count x (len u16 | utf-8)
/// frontmatter: count u16 | count x (key: len u16 | utf-8, value: property value)
/// ```
pub fn encode_zone_map(zm: &ZoneMaps) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_u8(zm.max_heading_depth);

    let heading_slugs = sorted_strings(&zm.heading_slugs);
    out.put_len_u16(heading_slugs.len(), "heading slug count");

    for value in heading_slugs {
        out.put_str_u16(value, "string length");
    }

    let heading_contents = sorted_strings(&zm.heading_contents);
    out.put_len_u16(heading_contents.len(), "heading content count");

    for value in heading_contents {
        out.put_str_u16(value, "string length");
    }

    let code_languages = sorted_strings(&zm.code_languages);
    out.put_len_u16(code_languages.len(), "code language count");

    for value in code_languages {
        out.put_str_u16(value, "string length");
    }

    let frontmatter_keys = sorted_strings(&zm.frontmatter_keys);
    out.put_len_u16(frontmatter_keys.len(), "frontmatter key count");

    for value in frontmatter_keys {
        out.put_str_u16(value, "string length");
    }

    match &zm.title {
        Some(title) => {
            out.put_bool(true);
            out.put_str_u16(title, "string length");
        }
        None => out.put_bool(false),
    }

    out.put_len_u16(zm.tags.len(), "tag count");

    for tag in &zm.tags {
        out.put_str_u16(tag, "string length");
    }

    out.put_len_u16(zm.frontmatter.len(), "frontmatter entry count");

    for (key, value) in &zm.frontmatter {
        out.put_str_u16(key, "string length");
        encode_property_value(value, &mut out);
    }

    out
}

pub fn decode_zone_map(data: &[u8]) -> Result<ZoneMaps, MqdbError> {
    let mut decoder = Decoder::new(data);

    let max_heading_depth = decoder.read_u8()?;

    let heading_slug_count = usize::from(decoder.read_u16()?);
    let mut heading_slugs = HashSet::with_capacity(heading_slug_count);

    for _ in 0..heading_slug_count {
        heading_slugs.insert(decoder.read_str_u16()?);
    }

    let heading_content_count = usize::from(decoder.read_u16()?);
    let mut heading_contents = HashSet::with_capacity(heading_content_count);

    for _ in 0..heading_content_count {
        heading_contents.insert(decoder.read_str_u16()?);
    }

    let code_language_count = usize::from(decoder.read_u16()?);
    let mut code_languages = HashSet::with_capacity(code_language_count);

    for _ in 0..code_language_count {
        code_languages.insert(decoder.read_str_u16()?);
    }

    let frontmatter_key_count = usize::from(decoder.read_u16()?);
    let mut frontmatter_keys = HashSet::with_capacity(frontmatter_key_count);

    for _ in 0..frontmatter_key_count {
        frontmatter_keys.insert(decoder.read_str_u16()?);
    }

    let title = match decoder.read_u8()? {
        0 => None,
        1 => Some(decoder.read_str_u16()?),
        value => return Err(invalid_data(format!("invalid title presence tag: {value}"))),
    };

    let tag_count = usize::from(decoder.read_u16()?);
    let mut tags = Vec::with_capacity(tag_count);

    for _ in 0..tag_count {
        tags.push(decoder.read_str_u16()?);
    }

    // Absent in zone maps written before front-matter values were persisted.
    let mut frontmatter = Vec::new();

    if !decoder.is_empty() {
        let count = usize::from(decoder.read_u16()?);
        frontmatter.reserve(count);

        for _ in 0..count {
            let key = decoder.read_str_u16()?;
            frontmatter.push((key, decode_property_value(&mut decoder)?));
        }
    }

    Ok(ZoneMaps {
        max_heading_depth,
        heading_slugs,
        heading_contents,
        code_languages,
        frontmatter_keys,
        title,
        tags,
        frontmatter,
    })
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_block_type() -> impl Strategy<Value = BlockType> {
        prop::sample::select(vec![
            BlockType::Heading,
            BlockType::Paragraph,
            BlockType::Code,
            BlockType::List,
            BlockType::TableCell,
            BlockType::TableRow,
            BlockType::TableAlign,
            BlockType::Blockquote,
            BlockType::HorizontalRule,
            BlockType::Html,
            BlockType::Yaml,
            BlockType::Toml,
            BlockType::Math,
            BlockType::Definition,
            BlockType::Footnote,
        ])
    }

    fn arb_property_value() -> impl Strategy<Value = PropertyValue> {
        let leaf = prop_oneof![
            Just(PropertyValue::Null),
            any::<String>().prop_map(PropertyValue::String),
            any::<i64>().prop_map(PropertyValue::Int),
            any::<f64>()
                .prop_filter("NaN != NaN", |f| !f.is_nan())
                .prop_map(PropertyValue::Float),
            any::<bool>().prop_map(PropertyValue::Bool),
        ];
        leaf.prop_recursive(3, 16, 4, |inner| {
            prop::collection::vec(inner, 0..4).prop_map(PropertyValue::Array)
        })
    }

    fn arb_span() -> impl Strategy<Value = Span> {
        (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(a, b, c, d)| Span {
            start_line: a as usize,
            start_col: b as usize,
            end_line: c as usize,
            end_col: d as usize,
        })
    }

    fn arb_block() -> impl Strategy<Value = Block> {
        (
            (any::<u32>(), any::<u32>(), arb_block_type()),
            any::<String>(),
            prop::option::of(arb_span()),
            (any::<u32>(), any::<u32>()),
            prop::collection::btree_map("[a-z_]{0,12}", arb_property_value(), 0..5),
        )
            .prop_map(
                |((id, document_id, block_type), content, span, (pre, post), props)| {
                    let mut properties = Properties::new();
                    for (k, v) in props {
                        properties.set(k, v);
                    }
                    Block {
                        id: BlockId::new(id),
                        document_id: DocumentId::new(document_id),
                        block_type,
                        content: content.into(),
                        span,
                        pre,
                        post,
                        properties,
                    }
                },
            )
    }

    proptest! {
        #[test]
        fn block_round_trips(block in arb_block()) {
            let bytes = encode_block(&block);
            let (decoded, used) = decode_block(&bytes).unwrap();
            prop_assert_eq!(used, bytes.len());
            prop_assert_eq!(decoded, block);
        }

        #[test]
        fn every_strict_prefix_of_a_block_is_an_error(block in arb_block(), cut in any::<prop::sample::Index>()) {
            let bytes = encode_block(&block);
            let n = cut.index(bytes.len());
            prop_assert!(decode_block(&bytes[..n]).is_err());
        }

        #[test]
        fn decoders_never_panic_on_arbitrary_bytes(data in prop::collection::vec(any::<u8>(), 0..256)) {
            let _ = decode_block(&data);
            let _ = decode_zone_map(&data);
            let _ = decode_table_rows(&data, 3, 3);
        }

        #[test]
        fn table_rows_round_trip(
            (cols, rows) in (1usize..5).prop_flat_map(|cols| (
                Just(cols),
                prop::collection::vec(prop::collection::vec(prop::option::of(any::<String>().prop_map(std::sync::Arc::<str>::from)), cols), 0..6),
            ))
        ) {
            let bytes = encode_table_rows(&rows);
            prop_assert_eq!(decode_table_rows(&bytes, rows.len(), cols).unwrap(), rows);
        }

        #[test]
        fn legacy_cells_decode_as_text(text in any::<String>()) {
            // Without the NULL length, every cell, even marker bytes, is text.
            let mut bytes = (text.len() as u32).to_le_bytes().to_vec();
            bytes.extend_from_slice(text.as_bytes());
            prop_assert_eq!(decode_table_rows(&bytes, 1, 1).unwrap(), vec![vec![Some(text.into())]]);
        }

        #[test]
        fn zone_map_round_trips(
            slugs in prop::collection::hash_set("[a-z-]{0,8}", 0..5),
            langs in prop::collection::hash_set("[a-z]{0,8}", 0..5),
            title in prop::option::of(any::<String>()),
            tags in prop::collection::vec("[a-z]{0,6}", 0..5),
            depth in 0u8..=6,
            frontmatter in prop::collection::vec(("[a-z]{1,6}", arb_property_value()), 0..4),
        ) {
            let zm = ZoneMaps {
                max_heading_depth: depth,
                heading_slugs: slugs,
                code_languages: langs,
                title,
                tags,
                frontmatter,
                ..Default::default()
            };
            let decoded = decode_zone_map(&encode_zone_map(&zm)).unwrap();
            prop_assert_eq!(decoded, zm);
        }
    }
}

#[cfg(test)]
mod encodable_tests {
    use super::*;

    #[test]
    fn a_property_key_longer_than_u8_is_rejected_not_a_panic() {
        let mut block = Block {
            id: BlockId::new(1),
            document_id: DocumentId::new(1),
            block_type: BlockType::Paragraph,
            content: Default::default(),
            span: None,
            pre: 0,
            post: 0,
            properties: Properties::new(),
        };
        block.properties.set("k".repeat(300), PropertyValue::Null);
        assert!(check_block_encodable(&block).is_err());
    }

    fn nested(depth: usize) -> PropertyValue {
        (0..depth).fold(PropertyValue::Null, |v, _| PropertyValue::Array(vec![v]))
    }

    #[test]
    fn an_array_nested_as_deep_as_allowed_round_trips_and_no_deeper() {
        let deepest = nested(MAX_ARRAY_DEPTH);
        assert!(check_property_value(&deepest).is_ok());
        let mut bytes = Vec::new();
        encode_property_value(&deepest, &mut bytes);
        assert_eq!(
            decode_property_value(&mut Decoder::new(&bytes)).unwrap(),
            deepest
        );
        assert!(check_property_value(&nested(MAX_ARRAY_DEPTH + 1)).is_err());
    }

    #[test]
    fn deeply_nested_arrays_from_older_files_decode() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut bytes = [0x05, 1, 0].repeat(MAX_ARRAY_DEPTH);
                bytes.push(0x00);
                let value = decode_property_value(&mut Decoder::new(&bytes)).unwrap();

                assert_eq!(value.clone(), nested(MAX_ARRAY_DEPTH));
                assert!(check_property_value(&value).is_ok());
                let mut again = Vec::new();
                encode_property_value(&value, &mut again);
                assert_eq!(again, bytes);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn arrays_nested_without_end_are_rejected() {
        let bytes = [PropTag::Array as u8, 1, 0].repeat(200_000);
        assert!(decode_property_value(&mut Decoder::new(&bytes)).is_err());
    }

    #[test]
    fn counts_the_data_cannot_hold_are_rejected() {
        assert!(decode_table_rows(&[], usize::MAX, 0).is_err());
        assert!(decode_table_rows(&[0; 8], 3, 1).is_err());
        assert!(decode_blocks(&[0; 64], u32::MAX).is_err());
        assert_eq!(decode_table_rows(&[], 0, 0).unwrap().len(), 0);
    }
}

#[cfg(test)]
mod prop_tag_tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Result<PropertyValue, MqdbError> {
        decode_property_value(&mut Decoder::new(bytes))
    }

    fn message(err: MqdbError) -> String {
        err.to_string()
    }

    #[rstest::rstest]
    #[case::just_past_array(0x06)]
    #[case::high_bit(0x80)]
    #[case::max(0xff)]
    fn an_unknown_tag_is_rejected(#[case] tag: u8) {
        let err = decode(&[tag]).unwrap_err();
        assert!(
            message(err).contains(&format!("unknown property value tag: {tag}")),
            "unexpected message"
        );
    }

    #[rstest::rstest]
    #[case(2)]
    #[case(0xff)]
    fn a_bool_other_than_zero_or_one_is_rejected(#[case] byte: u8) {
        let err = decode(&[0x04, byte]).unwrap_err();
        assert!(message(err).contains("invalid bool tag"));
    }

    #[test]
    fn each_tag_byte_is_stable() {
        let tag = |v: PropertyValue| {
            let mut out = Vec::new();
            encode_property_value(&v, &mut out);
            out[0]
        };
        assert_eq!(tag(PropertyValue::Null), 0x00);
        assert_eq!(tag(PropertyValue::String(String::new())), 0x01);
        assert_eq!(tag(PropertyValue::Int(0)), 0x02);
        assert_eq!(tag(PropertyValue::Float(0.0)), 0x03);
        assert_eq!(tag(PropertyValue::Bool(false)), 0x04);
        assert_eq!(tag(PropertyValue::Array(Vec::new())), 0x05);
    }

    #[test]
    fn a_value_cut_short_is_an_error_not_a_panic() {
        // An int tag without its 8 bytes, and an array promising an element.
        assert!(decode(&[0x02, 1, 2]).is_err());
        assert!(decode(&[0x05, 1, 0]).is_err());
        assert!(decode(&[]).is_err());
    }
}

#[cfg(test)]
mod null_cell_tests {
    use super::*;

    #[test]
    fn marker_bytes_from_older_files_decode_as_text() {
        let text = "\u{1}NULL";
        let mut bytes = (text.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(text.as_bytes());
        assert_eq!(
            decode_table_rows(&bytes, 1, 1).unwrap(),
            vec![vec![Some(text.into())]]
        );
    }

    #[test]
    fn null_and_text_cells_round_trip_apart() {
        let rows = vec![vec![None, Some("NULL".into()), Some("".into())]];
        assert_eq!(
            decode_table_rows(&encode_table_rows(&rows), 1, 3).unwrap(),
            rows
        );
    }
}
