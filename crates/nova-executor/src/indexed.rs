use std::path::Path;

use nova_core::error::{NovaError, Result};
use nova_core::{Document, NovaId};
use nova_index::{IndexCatalog, IndexDefinition, IndexKey};

use crate::ExecutionBackend;

/// Adds persistent index lifecycle and maintenance to any execution backend.
#[derive(Debug)]
pub struct IndexedBackend<B> {
    inner: B,
    indexes: IndexCatalog,
}

impl<B> IndexedBackend<B> {
    /// Opens an index catalog around `inner`.
    ///
    /// # Errors
    ///
    /// Returns a typed catalog I/O or corruption error.
    pub fn open(inner: B, index_directory: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            inner,
            indexes: IndexCatalog::open(index_directory)?,
        })
    }

    /// Borrows the persistent index catalog.
    #[must_use]
    pub const fn indexes(&self) -> &IndexCatalog {
        &self.indexes
    }

    /// Borrows the wrapped backend.
    #[must_use]
    pub const fn inner(&self) -> &B {
        &self.inner
    }

    /// Consumes the decorator and returns the wrapped backend.
    #[must_use]
    pub fn into_inner(self) -> B {
        self.inner
    }
}

impl<B: ExecutionBackend> ExecutionBackend for IndexedBackend<B> {
    fn get_document(&mut self, collection: &str, id: NovaId) -> Result<Option<Document>> {
        self.inner.get_document(collection, id)
    }

    fn visit(
        &mut self,
        collection: &str,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<()> {
        self.inner.visit(collection, visitor)
    }
    fn collection_counts(&self) -> Option<Vec<(String, usize)>> {
        self.inner.collection_counts()
    }

    fn scan(&mut self, collection: &str) -> Result<Vec<Document>> {
        self.inner.scan(collection)
    }

    fn insert(&mut self, collection: &str, document: Document) -> Result<NovaId> {
        self.indexes.validate_document(collection, &document)?;
        let id = self.inner.insert(collection, document.clone())?;
        if let Err(error) = self.indexes.insert_document(collection, &document) {
            return Err(rollback(&mut self.inner, error, |inner| {
                inner.delete(collection, id)
            }));
        }
        Ok(id)
    }

    fn replace(&mut self, collection: &str, document: Document) -> Result<()> {
        self.indexes.validate_document(collection, &document)?;
        let old = find_document(&mut self.inner, collection, document.id())?;
        self.inner.replace(collection, document.clone())?;
        if let Err(error) = self.indexes.replace_document(collection, &old, &document) {
            let id = document.id();
            return Err(rollback(&mut self.inner, error, |inner| {
                inner.replace(collection, old.clone()).map(|()| id)
            }));
        }
        Ok(())
    }

    fn delete(&mut self, collection: &str, id: NovaId) -> Result<()> {
        let old = find_document(&mut self.inner, collection, id)?;
        self.inner.delete(collection, id)?;
        if let Err(error) = self.indexes.delete_document(collection, &old) {
            return Err(rollback(&mut self.inner, error, |inner| {
                inner.insert(collection, old.clone())
            }));
        }
        Ok(())
    }

    fn create_collection(&mut self, name: &str) -> Result<()> {
        self.inner.create_collection(name)
    }

    fn drop_collection(&mut self, name: &str) -> Result<()> {
        // Index files are derived state. Removing them first keeps the durable
        // data authoritative if a later data deletion fails.
        self.indexes.drop_collection_indexes(name)?;
        self.inner.drop_collection(name)
    }

    fn create_index(&mut self, name: &str, collection: &str, field: &[String]) -> Result<()> {
        let documents = self.inner.scan(collection)?;
        self.indexes
            .create_index(name, collection, field.to_vec(), &documents)
    }

    fn drop_index(&mut self, name: &str) -> Result<()> {
        self.indexes.drop_index(name)
    }

    fn index_definitions(&self) -> Vec<IndexDefinition> {
        self.indexes.definitions()
    }

    fn scan_index(
        &mut self,
        collection: &str,
        index: &str,
        key: &IndexKey,
    ) -> Result<Vec<Document>> {
        let mut ids: std::collections::BTreeSet<NovaId> =
            self.indexes.lookup(index, key)?.into_iter().collect();
        if let IndexKey::Float64(value) = key {
            if value.get() == 0.0 {
                ids.extend(
                    self.indexes
                        .lookup(index, &IndexKey::float64(-value.get()))?,
                );
            }
        }
        self.inner.get_many(collection, &ids)
    }
}

fn find_document(
    backend: &mut impl ExecutionBackend,
    collection: &str,
    id: NovaId,
) -> Result<Document> {
    backend
        .get_document(collection, id)?
        .ok_or_else(|| NovaError::NotFound(format!("document {id}")))
}

/// Restores the wrapped backend after an index publication failure.
///
/// Returns the original index error when the data rollback succeeds, so a
/// caller observes one failure and neither layer retains the mutation. A
/// rollback failure is reported as an invalid state; the backend must be
/// reopened so recovery can reconcile data and index contents.
fn rollback<B, R>(
    backend: &mut B,
    error: NovaError,
    undo: impl FnOnce(&mut B) -> Result<R>,
) -> NovaError {
    match undo(backend) {
        Ok(_) => error,
        Err(rollback) => NovaError::InvalidState(format!(
            "index update failed ({error}) and data rollback failed ({rollback}); reopen the database"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryBackend;
    use nova_core::NovaValue;
    use std::fs;

    fn doc(seed: u64, score: i64) -> Document {
        let mut document = Document::new(NovaId::new(seed, [seed.to_le_bytes()[0]; 8]));
        document.insert("score", NovaValue::Int64(score));
        document
    }

    #[test]
    fn failed_index_publication_rolls_back_the_data_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let mut backend = IndexedBackend::open(MemoryBackend::new(), directory.path()).unwrap();
        backend.create_collection("c").unwrap();
        backend
            .create_index("by_score", "c", &["score".to_owned()])
            .unwrap();
        backend.insert("c", doc(1, 1)).unwrap();
        // Block the atomic snapshot rename so index publication fails.
        let tree = directory.path().join("by_score.nvix");
        fs::remove_file(&tree).unwrap();
        fs::create_dir(&tree).unwrap();
        assert!(backend.insert("c", doc(2, 2)).is_err());
        assert_eq!(backend.scan("c").unwrap().len(), 1);
        assert!(backend.get_document("c", doc(2, 2).id()).unwrap().is_none());
        assert_eq!(
            backend
                .indexes()
                .lookup("by_score", &IndexKey::Int64(2))
                .unwrap(),
            Vec::new()
        );
        assert_eq!(
            backend
                .indexes()
                .lookup("by_score", &IndexKey::Int64(1))
                .unwrap(),
            vec![doc(1, 1).id()]
        );
    }
}
