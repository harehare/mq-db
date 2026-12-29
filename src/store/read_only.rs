use std::ops::Deref;

use crate::{DocumentStore, MqdbError};

/// What a store may do, fixed by how it was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Access {
    #[default]
    Write,
    Snapshot,
    /// A snapshot without blocks, tables or views.
    Catalog,
}

/// A store read from a file without its writer lock, so it cannot be changed.
///
/// It reads as a [`DocumentStore`]; SQL that would change it fails with
/// [`MqdbError::ReadOnly`]. To write to the file use [`DocumentStore::open`].
///
/// ```compile_fail
/// let mut store = mq_db::DocumentStore::load("store.mq-db").unwrap();
/// store.add_str("# no").unwrap();
/// ```
pub struct ReadOnlyStore(DocumentStore);

impl ReadOnlyStore {
    pub(super) fn new(mut store: DocumentStore, access: Access) -> Self {
        store.access = access;
        Self(store)
    }

    /// [`DocumentStore::load_all_indexes`].
    pub fn load_all_indexes(&mut self) -> Result<(), MqdbError> {
        self.0.load_all_indexes()
    }

    /// An in-memory copy that can be changed. The file changes only if the copy
    /// is [`save`](DocumentStore::save)d, replacing whatever was written since.
    /// Fails for [`DocumentStore::load_catalog_only`], which did not read it all.
    pub fn into_in_memory(self) -> Result<DocumentStore, MqdbError> {
        let mut store = self.0;

        if store.access == Access::Catalog {
            return Err(MqdbError::Storage(
                "only the catalog was read; use `DocumentStore::load`".into(),
            ));
        }

        store.make_resident()?;
        store.access = Access::Write;
        Ok(store)
    }

    /// The same store as a `DocumentStore` that still refuses changes, for the
    /// `mq-db` program.
    #[doc(hidden)]
    pub fn into_unchanging(self) -> DocumentStore {
        self.0
    }
}

impl Deref for ReadOnlyStore {
    type Target = DocumentStore;

    fn deref(&self) -> &DocumentStore {
        &self.0
    }
}
