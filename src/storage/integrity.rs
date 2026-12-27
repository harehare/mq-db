//! Read-only integrity checks behind `mq-db check`.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::Path,
};

use super::*;
use crate::{
    document::ZoneMaps,
    indexes::DocumentIndex,
    sql::limits,
    storage::{
        codec::{check_zone_map_encodable, decode_zone_map, encode_zone_map},
        page::{PAGE_BODY_SIZE, PAGE_SIZE},
        record::BlobRef,
    },
    wal,
};

/// What [`inspect`] found.
#[derive(Debug, Default)]
pub(crate) struct Inspection {
    pub documents: usize,
    pub blocks: usize,
    pub superblocks: Option<[&'static str; 2]>,
    pub reachable_pages: u32,
    pub unreachable_pages: u32,
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

struct Owners {
    pages: HashMap<PageId, String>,
    /// The byte ranges of each shared page that a record covers, and whose they are.
    records: HashMap<PageId, Vec<(Range<usize>, String)>>,
    committed: u32,
}

impl Owners {
    fn track<T>(
        &mut self,
        storage: &mut Storage,
        name: &str,
        out: &mut Inspection,
        read: impl FnOnce(&mut Storage) -> Result<T, MqdbError>,
    ) -> Option<T> {
        storage.page_file.read_log = Some(Vec::new());
        let result = read(storage);
        let mut ids = storage.page_file.read_log.take().unwrap_or_default();
        ids.sort_unstable();

        for id in ids {
            self.check_committed(id, name, out);

            if let Some((_, other)) = self.records.get(&id).and_then(|r| r.first()) {
                out.problems
                    .push(format!("page {id} is used by both {other} and {name}"));
            }

            if let Some(other) = self.pages.insert(id, name.to_string()) {
                out.problems.push(if other == name {
                    format!("page {id} is referenced twice by {name}")
                } else {
                    format!("page {id} is used by both {other} and {name}")
                });
            }
        }

        result
            .map_err(|e| out.problems.push(format!("{name}: {e}")))
            .ok()
    }

    /// Like [`Self::track`] for bytes that may share their pages with others.
    fn track_record<T>(
        &mut self,
        storage: &mut Storage,
        name: &str,
        out: &mut Inspection,
        at: BlobRef,
        read: impl FnOnce(&mut Storage) -> Result<T, MqdbError>,
    ) -> Option<T> {
        let BlobRef::Packed { offset, len, .. } = at else {
            return self.track(storage, name, out, read);
        };

        storage.page_file.read_log = Some(Vec::new());
        let result = read(storage);
        let ids = storage.page_file.read_log.take().unwrap_or_default();
        let (mut start, mut left) = (usize::from(offset), len as usize);

        // The log is in chain order, which gives each page its part of the record.
        for id in ids {
            let range = start..start + left.min(PAGE_BODY_SIZE.saturating_sub(start));
            left -= range.len();
            start = 0;
            self.check_committed(id, name, out);

            if let Some(other) = self.pages.get(&id) {
                out.problems
                    .push(format!("page {id} is used by both {other} and {name}"));
            }

            let ranges = self.records.entry(id).or_default();

            if let Some((_, other)) = ranges
                .iter()
                .find(|(r, _)| r.start < range.end && range.start < r.end)
            {
                out.problems
                    .push(format!("page {id}: {name} overlaps {other}"));
            }

            ranges.push((range, name.to_string()));
        }

        result
            .map_err(|e| out.problems.push(format!("{name}: {e}")))
            .ok()
    }

    fn check_committed(&self, id: PageId, name: &str, out: &mut Inspection) {
        if id.get() >= self.committed {
            out.problems
                .push(format!("{name}: page {id} is past the committed end"));
        }
    }

    fn reaches(&self, id: PageId) -> bool {
        self.pages.contains_key(&id) || self.records.contains_key(&id)
    }
}

fn inspect_superblocks(page_file: &mut PageFile, out: &mut Inspection) -> Option<Superblock> {
    let mut slots: [Option<Superblock>; 2] = [None; 2];
    let mut states = ["damaged"; 2];

    for (i, slot) in Slot::BOTH.into_iter().enumerate() {
        let name = ["A", "B"][i];
        let page = page_file.read_page(slot.page());
        let _ = page_file.refresh_len();
        let Ok(page) = page else {
            out.warnings
                .push(format!("superblock {name} fails its checksum"));
            continue;
        };
        let fields = SuperblockFields::read(&page).expect("a page holds a superblock body");

        if fields.is_blank() {
            states[i] = "unused";
        } else if let Some(sb) = Superblock::decode(slot, &page, page_file.num_pages) {
            let generation = sb.generation;

            if slot != Slot::for_generation(generation) {
                out.problems.push(format!(
                    "superblock {name} holds generation {generation}, which belongs in the other slot"
                ));
            }

            slots[i] = Some(sb);
        } else if fields.has_magic() && fields.committed_pages > page_file.num_pages {
            out.problems.push(format!(
                "superblock {name} commits {} pages but the file holds {}",
                fields.committed_pages, page_file.num_pages
            ));
        } else {
            out.warnings
                .push(format!("superblock {name} is not a valid commit record"));
        }
    }

    let newest = slots.iter().flatten().copied().max_by_key(|s| s.generation);

    for i in 0..2 {
        if let Some(s) = slots[i] {
            states[i] = if Some(s) == newest {
                "current"
            } else {
                "previous"
            };
        }
    }

    if let Some(newest) = newest
        && newest.generation > Generation::FIRST
        && states.contains(&"unused")
    {
        out.warnings
            .push("one superblock was never written".to_string());
    }
    for (i, s) in slots.iter().enumerate() {
        if states[i] == "previous"
            && let Some(sb) = s
            && let Err(e) = read_catalog_segments(page_file, sb.catalog_root)
        {
            out.warnings
                .push(format!("the previous commit cannot be read: {e}"));
        }
    }

    out.superblocks = Some(states);
    newest
}

/// Checks a store file without writing to it. `Err` if it cannot be opened;
/// everything else is collected.
pub(crate) fn inspect(path: &Path) -> Result<Inspection, MqdbError> {
    let mut storage = Storage::open_read_only(path)?;
    let mut out = Inspection::default();
    let version = storage.page_file.version;
    let length = std::fs::metadata(path)?.len();

    let mut committed = storage.page_file.num_pages;

    if version.has_superblocks() {
        if let Some(sb) = inspect_superblocks(&mut storage.page_file, &mut out) {
            storage.generation = sb.generation;
            storage.catalog_root = sb.catalog_root;
            committed = sb.committed_pages;
        }

        if length % PAGE_SIZE as u64 != 0 {
            out.warnings
                .push("the file ends in a partial page".to_string());
        }
    }

    let mut owners = Owners {
        pages: HashMap::new(),
        records: HashMap::new(),
        committed,
    };
    if let Some(catalog) = owners.track(&mut storage, "the catalog", &mut out, |s| s.load_catalog())
    {
        let CatalogData {
            entries: documents,
            custom_tables: tables,
            tokenizer,
            vector_indexes,
            ..
        } = catalog;
        out.documents = documents.len();
        let mut seen = HashSet::new();

        for entry in &documents {
            limits::check()?;
            let name = format!("document {}", entry.document_id);

            if !seen.insert(entry.document_id) {
                out.problems.push(format!("{name} is catalogued twice"));
            }

            let read = |s: &mut Storage| {
                // An empty document still owns a page, which `read_blocks` skips.
                if entry.num_blocks == 0
                    && let Some(first) = entry.blocks_at
                {
                    s.read_block_bytes(Some(first))?;
                }
                s.read_blocks(entry.blocks_at, entry.num_blocks)
            };
            let blocks = match entry.blocks_at {
                Some(at) => owners.track_record(&mut storage, &name, &mut out, at, read),
                None => owners.track(&mut storage, &name, &mut out, read),
            };
            let zone_map = decode_zone_map(&entry.zone_map_bytes)
                .map_err(|e| out.problems.push(format!("{name}: zone map: {e}")))
                .ok();
            let index = entry
                .index_at
                .and_then(|index_at| {
                    owners.track_record(
                        &mut storage,
                        &format!("the index of {name}"),
                        &mut out,
                        index_at,
                        |s| {
                            let bytes = s.read_document_index(index_at)?;
                            // Older layouts are never used: indexes are rebuilt from blocks.
                            version
                                .has_current_index()
                                .then(|| DocumentIndex::from_bytes(&bytes))
                                .transpose()
                        },
                    )
                })
                .flatten();
            let Some(blocks) = blocks else { continue };
            out.blocks += blocks.len();

            if blocks.iter().any(|b| b.document_id != entry.document_id) {
                out.problems
                    .push(format!("{name} holds blocks of another document"));
            }

            if let Some(stored) = zone_map {
                compare_zone_maps(&name, stored, ZoneMaps::build(&blocks), &mut out);
            }

            if let Some(index) = index
                && index.to_bytes() != DocumentIndex::build(&blocks, tokenizer).to_bytes()
            {
                out.problems
                    .push(format!("the index of {name} does not match its blocks"));
            }
        }

        let mut table_rows = HashMap::new();

        for table in &tables {
            limits::check()?;
            let name = format!("table {}", table.name);
            table_rows.insert(table.name.as_str(), table);
            let rows = owners.track(&mut storage, &name, &mut out, |s| {
                s.read_table_rows(table.first_row_page, table.num_rows, table.columns.len())
            });
            if let Some(rows) = rows
                && rows.len() != table.num_rows as usize
            {
                out.problems.push(format!(
                    "{name} records {} rows but holds {}",
                    table.num_rows,
                    rows.len()
                ));
            }
        }

        for entry in &vector_indexes {
            limits::check()?;
            let name = format!("vector index {}", entry.name);
            let index = owners.track(&mut storage, &name, &mut out, |s| {
                crate::vector::HnswIndex::from_bytes(&s.read_index_bytes(entry.first_page)?)
            });
            let Some(table) = table_rows.get(entry.table.as_str()) else {
                out.problems
                    .push(format!("{name} refers to missing table {}", entry.table));
                continue;
            };
            if entry.table_rows <= table.num_rows
                && index.is_some_and(|i| i.keys().iter().any(|&k| k >= entry.table_rows))
            {
                out.problems
                    .push(format!("{name} points past the rows of {}", entry.table));
            }
        }
    }

    let first_data_page = if version.has_superblocks() {
        PageId::new(Slot::B.page().get() + 1)
    } else {
        PageId::new(1)
    };
    let mut damaged = Vec::new();

    for id in (first_data_page.get()..storage.page_file.num_pages).map(PageId::new) {
        if owners.reaches(id) {
            continue;
        }

        limits::check()?;
        out.unreachable_pages += 1;

        if storage.page_file.read_page(id).is_err() {
            damaged.push(id);
        }
    }

    out.reachable_pages = storage.page_file.num_pages - out.unreachable_pages;

    if let Some(first) = damaged.first() {
        out.warnings.push(format!(
            "{} unreachable pages are damaged (first: page {first})",
            damaged.len()
        ));
    }

    Ok(out)
}

fn compare_zone_maps(name: &str, mut stored: ZoneMaps, built: ZoneMaps, out: &mut Inspection) {
    if let Err(e) = check_zone_map_encodable(&built) {
        out.problems.push(format!("{name}: {e}"));
        return;
    }

    if stored.frontmatter.is_empty() && !built.frontmatter.is_empty() {
        out.warnings
            .push(format!("the zone map of {name} lacks front-matter values"));
        stored.frontmatter = built.frontmatter.clone();
    }

    if encode_zone_map(&stored) != encode_zone_map(&built) {
        out.problems
            .push(format!("the zone map of {name} does not match its blocks"));
    }
}

/// What [`inspect_wal`] found.
pub(crate) struct WalInspection {
    pub header: wal::Header,
    pub last_generation: Option<Generation>,
    /// `in_sync`, `redo_pending` or `out_of_step`.
    pub state: &'static str,
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

/// Checks the log's own chain and that it continues the store, without repair.
pub(crate) fn inspect_wal(path: &Path, wal_path: &Path) -> Result<WalInspection, MqdbError> {
    let mut page_file = PageFile::open_read_only(path)?;
    let db = newest_superblock(&mut page_file);
    let generation = db.as_ref().map_or(Generation::default(), |(g, _, _)| *g);

    let mut groups = wal::Groups::open(wal_path)?;
    let header = groups.header;
    let mut problems = Vec::new();
    let mut last: Option<wal::Commit> = None;
    let mut at_store: Option<wal::Commit> = None;

    while let Some(group) = groups.next_group_polled(limits::check)? {
        let c = group.commit;
        let previous = last
            .as_ref()
            .map_or(header.base_generation, |l| l.generation);
        let retry = last.is_some() && c.generation == previous;

        if Some(c.generation) != previous.next() && !retry {
            problems.push(format!(
                "the log jumps from generation {previous} to {}",
                c.generation
            ));
        }

        if !Superblock::decode(c.slot, &c.superblock, u32::MAX)
            .is_some_and(|sb| (sb.generation, sb.catalog_root) == (c.generation, c.catalog_root))
        {
            problems.push(format!(
                "the log's commit {} disagrees with its superblock",
                c.generation
            ));
        }
        if c.generation == generation {
            at_store = Some(c.clone());
        }

        last = Some(c);
    }

    let last_generation = last.as_ref().map(|l| l.generation);
    if last_generation.is_some_and(|g| Some(g) > generation.next())
        && Storage::peek_commit(path).is_ok_and(|c| c.generation > generation)
    {
        last = at_store.clone();
    }
    let _ = page_file.refresh_len();
    let mut warnings = Vec::new();

    if groups.damaged {
        warnings.push("the log ends in an unfinished or damaged record".to_string());
    }

    let in_sync = match (&last, &db) {
        (None, Some(_)) => {
            header.base_generation == generation
                && header.base_digest == superblock_fingerprint(&db, &mut page_file)
        }
        (Some(c), Some((g, slot, image))) if c.generation == *g => {
            commit_matches_file(c, *slot, image, &mut page_file)
        }
        _ => false,
    };
    let state = if in_sync {
        "in_sync"
    } else if matches!((&last, &db), (Some(c), Some((g, ..))) if Some(c.generation) == g.next())
        // From the scan above: a second one could outlast the deadline.
        && log_continuation(header, at_store.as_ref(), &db, &mut page_file).is_some()
    {
        "redo_pending"
    } else {
        "out_of_step"
    };
    Ok(WalInspection {
        header,
        last_generation,
        state,
        problems,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::catalog::CatalogEntry;
    use crate::storage::catalog::CustomTableEntry;

    #[test]
    fn a_page_referenced_twice_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut storage = Storage::create(&db).unwrap();
        let (first, _) = storage
            .write_table_rows(&[vec![Some("a".to_string())]])
            .unwrap()
            .unwrap();
        let table = |name: &str| CustomTableEntry {
            name: name.into(),
            columns: vec!["c".into()],
            first_row_page: Some(first),
            last_row_page: Some(first),
            num_rows: 1,
            not_null: vec![],
            unique: vec![],
            types: vec![],
            defaults: vec![],
            indexes: vec![],
        };
        storage
            .flush_catalog(&CatalogRef {
                custom_tables: &[table("a"), table("b")],
                ..Default::default()
            })
            .unwrap();
        let found = inspect(&db).unwrap();
        assert_eq!(
            found.problems,
            [format!("page {first} is used by both table a and table b")]
        );
    }

    fn table(name: &str, first_row_page: Option<PageId>, num_rows: u32) -> CustomTableEntry {
        CustomTableEntry {
            name: name.into(),
            columns: vec!["c".into()],
            first_row_page,
            last_row_page: first_row_page,
            num_rows,
            not_null: vec![],
            unique: vec![],
            types: vec![],
            defaults: vec![],
            indexes: vec![],
        }
    }

    fn inspect_table(storage: &mut Storage, table: CustomTableEntry) -> Vec<String> {
        storage
            .flush_catalog(&CatalogRef {
                custom_tables: &[table],
                ..Default::default()
            })
            .unwrap();
        inspect(&storage.path).unwrap().problems
    }

    #[test]
    fn rows_without_a_first_page_are_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = Storage::create(&dir.path().join("s.mq-db")).unwrap();
        assert_eq!(
            inspect_table(&mut storage, table("t", None, 100)),
            ["table t records 100 rows but holds 0"]
        );
    }

    #[test]
    fn a_segment_listed_twice_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = Storage::create(&dir.path().join("s.mq-db")).unwrap();
        let (segment, _) = storage
            .write_table_rows(&[vec![Some("a".to_string())]])
            .unwrap()
            .unwrap();
        let entry = [segment.get().to_le_bytes(), 1u32.to_le_bytes()].concat();
        let (directory, _) = storage
            .write_len_prefixed_chain(&entry.repeat(2), PageType::TableDir)
            .unwrap();
        assert_eq!(
            inspect_table(&mut storage, table("t", Some(directory), 2)),
            [format!("page {segment} is referenced twice by table t")]
        );
    }

    #[test]
    fn the_page_of_an_empty_document_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut store = crate::DocumentStore::new();
        store.upsert_document(Path::new("empty.md"), "").unwrap();
        store.save(&db).unwrap();

        let CatalogData { entries, .. } = Storage::open_read_only(&db)
            .unwrap()
            .load_catalog()
            .unwrap();
        assert_eq!(entries[0].num_blocks, 0);
        let page = entries[0]
            .blocks_at
            .expect("an empty document owns a page")
            .first_page();
        let healthy = inspect(&db).unwrap();
        assert!(healthy.problems.is_empty(), "{:?}", healthy.problems);
        // Only the catalog `Storage::create` wrote.
        assert_eq!(healthy.unreachable_pages, 1);

        let mut bytes = std::fs::read(&db).unwrap();
        bytes[page.get() as usize * PAGE_SIZE + 100] ^= 0xff;
        std::fs::write(&db, bytes).unwrap();
        // Its index is in the same page.
        let id = entries[0].document_id;
        let damage = format!("Storage error: checksum mismatch for page {page}");
        assert_eq!(
            inspect(&db).unwrap().problems,
            [
                format!("document {id}: {damage}"),
                format!("the index of document {id}: {damage}")
            ]
        );
    }

    #[test]
    fn records_that_overlap_are_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        let mut storage = Storage::create(&db).unwrap();
        let at = storage.write_packed(&[0; 40]).unwrap();
        let entry = |id, at| CatalogEntry {
            document_id: crate::block::DocumentId::new(id),
            path: None,
            blocks_at: None,
            num_blocks: 0,
            zone_map_bytes: encode_zone_map(&ZoneMaps::default()),
            index_at: Some(at),
        };
        storage
            .flush_catalog(&CatalogRef {
                entries: &[entry(0, at), entry(1, at)],
                ..Default::default()
            })
            .unwrap();
        drop(storage);

        let page = at.first_page();
        let problems = inspect(&db).unwrap().problems;
        let want = format!("page {page}: the index of document 1 overlaps the index of document 0");
        assert!(problems.contains(&want), "{problems:?}");
    }

    /// A file at generation 3: superblock A holds it, B holds generation 2.
    fn two_commit_db(dir: &Path) -> PathBuf {
        let db = dir.join("s.mq-db");
        let mut storage = Storage::create(&db).unwrap();
        storage.flush_catalog(&CatalogRef::default()).unwrap();
        storage.flush_catalog(&CatalogRef::default()).unwrap();
        db
    }

    fn overwrite_slot(db: &Path, slot: Slot, image: &[u8; PAGE_SIZE]) {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(db).unwrap();
        file.seek(SeekFrom::Start(
            u64::from(slot.page().get()) * PAGE_SIZE as u64,
        ))
        .unwrap();
        file.write_all(image).unwrap();
    }

    fn read_slot(db: &Path, slot: Slot) -> Superblock {
        let mut file = PageFile::open_read_only(db).unwrap();
        let page = file.read_page(slot.page()).unwrap();
        Superblock::decode(slot, &page, u32::MAX).unwrap()
    }

    fn has(messages: &[String], needle: &str) -> bool {
        messages.iter().any(|m| m.contains(needle))
    }

    #[test]
    fn healthy_superblocks_are_current_and_previous() {
        let dir = tempfile::tempdir().unwrap();
        let db = two_commit_db(dir.path());
        let found = inspect(&db).unwrap();
        assert_eq!(found.superblocks, Some(["current", "previous"]));
        assert!(found.problems.is_empty(), "{:?}", found.problems);
    }

    #[test]
    fn a_superblock_with_no_magic_is_unused() {
        let dir = tempfile::tempdir().unwrap();
        let db = two_commit_db(dir.path());
        let blank = make_page(PageType::Superblock, Slot::B.page(), None, &[]);
        overwrite_slot(&db, Slot::B, &blank);
        let found = inspect(&db).unwrap();
        assert_eq!(found.superblocks, Some(["current", "unused"]));
        assert!(has(&found.warnings, "one superblock was never written"));
    }

    #[test]
    fn a_generation_in_the_wrong_slot_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let db = two_commit_db(dir.path());
        let in_a = read_slot(&db, Slot::A);
        overwrite_slot(&db, Slot::B, &in_a.encode(Slot::B));
        let found = inspect(&db).unwrap();
        assert!(
            has(
                &found.problems,
                "superblock B holds generation 3, which belongs in the other slot"
            ),
            "{:?}",
            found.problems
        );
    }

    #[test]
    fn a_superblock_that_fails_validation_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let db = two_commit_db(dir.path());
        let invalid = Superblock {
            generation: Generation::ZERO,
            catalog_root: PageId::new(3),
            committed_pages: 4,
        };
        overwrite_slot(&db, Slot::B, &invalid.encode(Slot::B));
        let found = inspect(&db).unwrap();
        assert!(
            has(&found.warnings, "superblock B is not a valid commit record"),
            "{:?}",
            found.warnings
        );
    }

    #[test]
    fn a_superblock_committing_more_pages_than_the_file_holds_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let db = two_commit_db(dir.path());
        let greedy = Superblock {
            generation: Generation::new(2),
            catalog_root: PageId::new(3),
            committed_pages: 1_000_000,
        };
        overwrite_slot(&db, Slot::B, &greedy.encode(Slot::B));
        let found = inspect(&db).unwrap();
        assert!(
            has(
                &found.problems,
                "superblock B commits 1000000 pages but the file holds"
            ),
            "{:?}",
            found.problems
        );
    }
}
