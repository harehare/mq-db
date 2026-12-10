use super::*;

#[test]
fn block_codec_round_trip_all_block_types() {
    let block_types = [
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
    ];

    for (index, block_type) in block_types.into_iter().enumerate() {
        let block = sample_block(block_type, index as u32 + 1);
        let encoded = encode_block(&block);
        let (decoded, consumed) = decode_block(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, block);
    }
}

#[test]
fn zone_map_codec_round_trip() {
    let mut zone_maps = ZoneMaps {
        max_heading_depth: 4,
        heading_slugs: ["intro".to_string(), "usage".to_string()]
            .into_iter()
            .collect(),
        heading_contents: ["Intro".to_string(), "Usage".to_string()]
            .into_iter()
            .collect(),
        code_languages: ["rust".to_string(), "python".to_string()]
            .into_iter()
            .collect(),
        frontmatter_keys: ["title".to_string(), "tags".to_string()]
            .into_iter()
            .collect(),
        title: Some("Storage Spec".to_string()),
        tags: vec!["db".to_string(), "markdown".to_string()],
        frontmatter: vec![
            ("tags".to_string(), PropertyValue::Array(vec!["db".into()])),
            (
                "title".to_string(),
                PropertyValue::String("Storage Spec".into()),
            ),
        ],
    };
    let encoded = encode_zone_map(&zone_maps);
    let decoded = decode_zone_map(&encoded).unwrap();
    assert_eq!(decoded, zone_maps);

    zone_maps.title = None;
    let encoded_without_title = encode_zone_map(&zone_maps);
    let decoded_without_title = decode_zone_map(&encoded_without_title).unwrap();
    assert_eq!(decoded_without_title, zone_maps);
}

#[rstest]
#[case(BlockType::Heading)]
#[case(BlockType::Paragraph)]
#[case(BlockType::Code)]
#[case(BlockType::List)]
#[case(BlockType::TableCell)]
#[case(BlockType::TableRow)]
#[case(BlockType::TableAlign)]
#[case(BlockType::Blockquote)]
#[case(BlockType::HorizontalRule)]
#[case(BlockType::Html)]
#[case(BlockType::Yaml)]
#[case(BlockType::Toml)]
#[case(BlockType::Math)]
#[case(BlockType::Definition)]
#[case(BlockType::Footnote)]
fn block_codec_round_trip_param(#[case] block_type: BlockType) {
    let block = sample_block(block_type, 42);
    let encoded = encode_block(&block);
    let (decoded, consumed) = decode_block(&encoded).unwrap();
    assert_eq!(consumed, encoded.len());
    assert_eq!(decoded, block);
}

#[rstest]
#[case(Some("My Title"))]
#[case(None)]
#[case(Some("title with spaces and unicode: こんにちは"))]
fn zone_map_title_round_trip_param(#[case] title: Option<&str>) {
    let zone_maps = ZoneMaps {
        max_heading_depth: 3,
        heading_slugs: ["intro", "usage"].iter().map(|s| s.to_string()).collect(),
        heading_contents: ["Intro", "Usage"].iter().map(|s| s.to_string()).collect(),
        code_languages: ["rust", "python"].iter().map(|s| s.to_string()).collect(),
        frontmatter_keys: ["title", "tags"].iter().map(|s| s.to_string()).collect(),
        title: title.map(|s| s.to_string()),
        tags: vec!["db".to_string(), "markdown".to_string()],
        frontmatter: Vec::new(),
    };
    let encoded = encode_zone_map(&zone_maps);
    let decoded = decode_zone_map(&encoded).unwrap();
    assert_eq!(decoded, zone_maps);
}

#[test]
fn zone_map_without_frontmatter_section_decodes_as_empty() {
    let zone_maps = ZoneMaps {
        title: Some("Old".to_string()),
        ..ZoneMaps::default()
    };
    let mut encoded = encode_zone_map(&zone_maps);
    encoded.truncate(encoded.len() - 2);
    assert_eq!(decode_zone_map(&encoded).unwrap(), zone_maps);
}
