use std::{collections::HashSet, path::PathBuf};

use crate::block::{Block, BlockType, DocumentId, PropertyValue};
use crate::storage::page::PageId;

/// Per-document statistics (zone maps) used to skip documents.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZoneMaps {
    /// Maximum heading depth (1–6) found in the document.
    pub max_heading_depth: u8,
    /// Heading slugs (lowercased, hyphenated).
    pub heading_slugs: HashSet<String>,
    /// Plain-text heading contents.
    pub heading_contents: HashSet<String>,
    /// Code-block language tags.
    pub code_languages: HashSet<String>,
    /// Top-level front-matter keys.
    pub frontmatter_keys: HashSet<String>,
    /// Front-matter `title`, or the first H1.
    pub title: Option<String>,
    /// Front-matter `tags`.
    pub tags: Vec<String>,
    /// Top-level front-matter entries, sorted by key.
    pub frontmatter: Vec<(String, PropertyValue)>,
}

/// A parsed Markdown document stored in the database.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub id: DocumentId,
    /// Source file path, if the document was loaded from disk.
    pub path: Option<PathBuf>,
    /// Flattened, interval-indexed block list.
    pub blocks: Vec<Block>,
    /// Authoritative block count, valid even when `blocks` is empty (lazy mode).
    pub block_count: u32,
    pub zone_maps: ZoneMaps,
    /// First page of this document's block chain. Used for on-demand block loading.
    pub(crate) first_block_page: Option<PageId>,
    /// First page of the persisted secondary index, if stored.
    pub(crate) index_start_page: Option<PageId>,
}

impl Document {
    pub fn new(id: DocumentId, path: Option<PathBuf>, blocks: Vec<Block>) -> Self {
        let zone_maps = ZoneMaps::build(&blocks);
        Self::from_parts(id, path, blocks, zone_maps)
    }

    pub fn from_parts(
        id: DocumentId,
        path: Option<PathBuf>,
        blocks: Vec<Block>,
        zone_maps: ZoneMaps,
    ) -> Self {
        let block_count = blocks.len() as u32;
        Self {
            id,
            path,
            blocks,
            block_count,
            zone_maps,
            first_block_page: None,
            index_start_page: None,
        }
    }

    /// Construct from catalog metadata only; `blocks` will be empty.
    pub fn from_catalog(
        id: DocumentId,
        path: Option<PathBuf>,
        block_count: u32,
        zone_maps: ZoneMaps,
    ) -> Self {
        Self {
            id,
            path,
            blocks: Vec::new(),
            block_count,
            zone_maps,
            first_block_page: None,
            index_start_page: None,
        }
    }

    /// [`Self::from_catalog`] with the block chain's first page, for lazy loading.
    pub(crate) fn from_catalog_lazy(
        id: DocumentId,
        path: Option<PathBuf>,
        block_count: u32,
        zone_maps: ZoneMaps,
        first_block_page: Option<PageId>,
        index_start_page: Option<PageId>,
    ) -> Self {
        Self {
            id,
            path,
            blocks: Vec::new(),
            block_count,
            zone_maps,
            first_block_page,
            index_start_page,
        }
    }

    /// The block following `block`'s entire section, if any.
    pub fn next_sibling<'a>(&'a self, block: &Block) -> Option<&'a Block> {
        let target_pre = block.post + 1;
        self.blocks.iter().find(|b| b.pre == target_pre)
    }

    /// The first block inside `block`'s section, if any.
    pub fn first_child<'a>(&'a self, block: &Block) -> Option<&'a Block> {
        let target_pre = block.pre + 1;
        self.blocks.iter().find(|b| b.pre == target_pre)
    }

    /// All blocks under `ancestor` in the section hierarchy.
    pub fn descendants_of<'a>(&'a self, ancestor: &Block) -> impl Iterator<Item = &'a Block> {
        let (anc_pre, anc_post) = (ancestor.pre, ancestor.post);
        self.blocks
            .iter()
            .filter(move |b| b.is_under_interval(anc_pre, anc_post))
    }
}

impl ZoneMaps {
    pub fn build(blocks: &[Block]) -> Self {
        let mut maps = ZoneMaps::default();

        for block in blocks {
            match &block.block_type {
                BlockType::Heading => {
                    if let Some(d) = block.heading_depth() {
                        maps.max_heading_depth = maps.max_heading_depth.max(d);
                    }

                    maps.heading_contents.insert(block.content.clone());

                    if let Some(PropertyValue::String(slug)) = block.properties.get("slug") {
                        maps.heading_slugs.insert(slug.clone());
                    }

                    // Front-matter `title` takes precedence
                    if block.heading_depth() == Some(1) && maps.title.is_none() {
                        maps.title = Some(block.content.clone());
                    }
                }
                BlockType::Code => {
                    if let Some(lang) = block.code_lang() {
                        maps.code_languages.insert(lang.to_string());
                    }
                }
                BlockType::Yaml | BlockType::Toml => {
                    for (k, v) in block.properties.iter() {
                        maps.frontmatter_keys.insert(k.clone());
                        maps.frontmatter.push((k.clone(), v.clone()));
                        if k == "title"
                            && let PropertyValue::String(s) = v
                        {
                            maps.title = Some(s.clone());
                        }
                        if k == "tags"
                            && let PropertyValue::Array(arr) = v
                        {
                            maps.tags = arr
                                .iter()
                                .filter_map(|pv| pv.as_str().map(|s| s.to_string()))
                                .collect();
                        }
                    }
                }
                _ => {}
            }
        }

        maps.frontmatter.sort_by(|a, b| a.0.cmp(&b.0));
        maps
    }
}
