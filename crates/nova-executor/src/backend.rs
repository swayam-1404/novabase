use std::collections::BTreeMap;

use nova_core::document::Document;
use nova_core::error::{NovaError, Result};
use nova_core::nova_id::NovaId;
use nova_index::{IndexDefinition, IndexKey};
use nova_planner::{AccessPath, RangeDirection};

/// Storage operations required by the Phase 7 query executor.
///
/// Implementations decide how collections are persisted. Scans must return a
/// deterministic order; later planner/index phases can supply alternative
/// access paths without changing expression or pipeline semantics.
pub trait ExecutionBackend {
    /// Returns collection names and document counts, if the backend exposes a catalog.
    fn collection_counts(&self) -> Option<Vec<(String, usize)>> {
        None
    }

    /// Returns every document in a collection in deterministic scan order.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the collection is unavailable.
    fn scan(&mut self, collection: &str) -> Result<Vec<Document>>;

    /// Looks up a document by ID. Embedding backends can override the scan fallback.
    ///
    /// # Errors
    /// Returns a backend read error.
    fn get_document(&mut self, collection: &str, id: NovaId) -> Result<Option<Document>> {
        Ok(self
            .scan(collection)?
            .into_iter()
            .find(|doc| doc.id() == id))
    }

    /// Fetches the sorted subset of IDs. The fallback scans once.
    ///
    /// # Errors
    /// Returns a backend read error.
    fn get_many(
        &mut self,
        collection: &str,
        ids: &std::collections::BTreeSet<NovaId>,
    ) -> Result<Vec<Document>> {
        Ok(self
            .scan(collection)?
            .into_iter()
            .filter(|doc| ids.contains(&doc.id()))
            .collect())
    }

    /// Reads a homogeneous range, or returns None for a full scan fallback.
    ///
    /// # Errors
    /// Returns a backend read error.
    fn scan_range(
        &mut self,
        _collection: &str,
        _index: &str,
        _key: &IndexKey,
        _direction: RangeDirection,
    ) -> Result<Option<Vec<Document>>> {
        Ok(None)
    }

    /// Returns a cheap collection cardinality when exposed by this backend.
    fn collection_size(&self, _collection: &str) -> Option<usize> {
        None
    }

    /// Returns a bounded estimate for an access path. Range estimates are
    /// available only if all row values are comparable to the range endpoints.
    fn estimate(&self, _access: &AccessPath) -> Option<usize> {
        None
    }

    /// Visits candidates in document ID order. False means the caller should
    /// use a collection scan. A fallback must leave the visitor untouched.
    ///
    /// # Errors
    /// Returns a backend or visitor error.
    fn visit_access(
        &mut self,
        access: &AccessPath,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<bool> {
        let docs = match access {
            AccessPath::PrimaryKey { collection, id } => {
                self.get_document(collection, *id)?.into_iter().collect()
            }
            AccessPath::IndexScan {
                collection,
                index,
                key,
            } => self.scan_index(collection, index, key)?,
            AccessPath::IndexRange {
                collection,
                index,
                key,
                direction,
            } => {
                let Some(rows) = self.scan_range(collection, index, key, *direction)? else {
                    return Ok(false);
                };
                rows
            }
            _ => return Ok(false),
        };
        for doc in docs {
            if !visitor(&doc)? {
                break;
            }
        }
        Ok(true)
    }

    /// Observes the execution deadline at a cooperative cancellation point.
    ///
    /// # Errors
    /// Returns a timeout if the deadline has expired.
    fn check_work(&self) -> Result<()> {
        Ok(())
    }

    /// Maximum materialized documents for this execution context.
    fn materialized_limit(&self) -> usize {
        usize::MAX
    }

    /// Reads candidates in ID order. Returning false stops the scan.
    ///
    /// # Errors
    /// Returns a backend or visitor error.
    fn visit(
        &mut self,
        collection: &str,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<()> {
        for doc in self.scan(collection)? {
            if !visitor(&doc)? {
                break;
            }
        }
        Ok(())
    }

    /// Applies a statement's replacements. Custom backends can implement an
    /// atomic write transaction. The default compensates successful operations
    /// if a subsequent call fails.
    ///
    /// # Errors
    /// Returns an error from storage or a rollback failure.
    fn replace_many(&mut self, collection: &str, documents: Vec<Document>) -> Result<()> {
        let mut old = Vec::with_capacity(documents.len());
        for doc in documents {
            let id = doc.id();
            let step = (|| {
                let before = self
                    .get_document(collection, id)?
                    .ok_or_else(|| NovaError::NotFound(format!("document {id}")))?;
                self.replace(collection, doc)?;
                Ok(before)
            })();
            match step {
                Ok(before) => old.push(before),
                Err(error) => {
                    for before in old.into_iter().rev() {
                        self.replace(collection, before).map_err(|rollback| {
                            NovaError::InvalidState(format!(
                                "update rollback failed after {error}: {rollback}"
                            ))
                        })?;
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Applies a statement's deletions. Custom backends can provide a transaction.
    ///
    /// # Errors
    /// Returns an error from storage or a rollback failure.
    fn delete_many(&mut self, collection: &str, ids: Vec<NovaId>) -> Result<()> {
        let mut old = Vec::with_capacity(ids.len());
        for id in ids {
            let step = (|| {
                let before = self
                    .get_document(collection, id)?
                    .ok_or_else(|| NovaError::NotFound(format!("document {id}")))?;
                self.delete(collection, id)?;
                Ok(before)
            })();
            match step {
                Ok(before) => old.push(before),
                Err(error) => {
                    for before in old.into_iter().rev() {
                        self.insert(collection, before).map_err(|rollback| {
                            NovaError::InvalidState(format!(
                                "delete rollback failed after {error}: {rollback}"
                            ))
                        })?;
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Inserts one document.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error for a missing collection, duplicate id,
    /// or persistence failure.
    fn insert(&mut self, collection: &str, document: Document) -> Result<NovaId>;

    /// Replaces an existing document with the same id.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the collection/document is missing
    /// or persistence fails.
    fn replace(&mut self, collection: &str, document: Document) -> Result<()>;

    /// Deletes one existing document.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the collection/document is missing
    /// or persistence fails.
    fn delete(&mut self, collection: &str, id: NovaId) -> Result<()>;

    /// Creates an empty collection.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error if the collection exists or creation
    /// fails.
    fn create_collection(&mut self, name: &str) -> Result<()>;

    /// Drops a collection and all of its documents.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error if the collection is missing or removal
    /// fails.
    fn drop_collection(&mut self, name: &str) -> Result<()>;

    /// Creates and backfills a single-field index.
    ///
    /// # Errors
    ///
    /// The default returns [`NovaError::Unsupported`]. Index-capable backends
    /// return typed catalog, value, or persistence errors.
    fn create_index(&mut self, _name: &str, _collection: &str, _field: &[String]) -> Result<()> {
        Err(NovaError::Unsupported(
            "backend does not provide persistent indexes".to_owned(),
        ))
    }

    /// Drops a named index.
    ///
    /// # Errors
    ///
    /// The default returns [`NovaError::Unsupported`].
    fn drop_index(&mut self, _name: &str) -> Result<()> {
        Err(NovaError::Unsupported(
            "backend does not provide persistent indexes".to_owned(),
        ))
    }

    /// Returns index definitions visible to the planner.
    #[must_use]
    fn index_definitions(&self) -> Vec<IndexDefinition> {
        Vec::new()
    }

    /// Reads candidate documents for one exact index key.
    ///
    /// # Errors
    ///
    /// The default returns [`NovaError::Unsupported`].
    fn scan_index(
        &mut self,
        _collection: &str,
        _index: &str,
        _key: &IndexKey,
    ) -> Result<Vec<Document>> {
        Err(NovaError::Unsupported(
            "backend does not provide index scans".to_owned(),
        ))
    }
}

/// Deterministic in-memory backend for embedding and executor verification.
#[derive(Debug, Default, Clone)]
pub struct MemoryBackend {
    pub(crate) collections: BTreeMap<String, BTreeMap<NovaId, Document>>,
}

impl MemoryBackend {
    /// Creates an empty backend.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            collections: BTreeMap::new(),
        }
    }

    /// Returns the number of collections.
    #[must_use]
    pub fn collection_count(&self) -> usize {
        self.collections.len()
    }

    /// Returns the number of documents in a collection, or `None` if absent.
    #[must_use]
    pub fn collection_len(&self, name: &str) -> Option<usize> {
        self.collections.get(name).map(BTreeMap::len)
    }

    fn collection_mut(&mut self, name: &str) -> Result<&mut BTreeMap<NovaId, Document>> {
        self.collections
            .get_mut(name)
            .ok_or_else(|| NovaError::NotFound(format!("collection {name:?}")))
    }
}

impl ExecutionBackend for MemoryBackend {
    fn get_many(
        &mut self,
        collection: &str,
        ids: &std::collections::BTreeSet<NovaId>,
    ) -> Result<Vec<Document>> {
        let rows = self.collection_mut(collection)?;
        Ok(ids.iter().filter_map(|id| rows.get(id).cloned()).collect())
    }
    fn get_document(&mut self, collection: &str, id: NovaId) -> Result<Option<Document>> {
        Ok(self.collection_mut(collection)?.get(&id).cloned())
    }
    fn visit(
        &mut self,
        collection: &str,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<()> {
        for doc in self.collection_mut(collection)?.values() {
            if !visitor(doc)? {
                break;
            }
        }
        Ok(())
    }
    fn replace_many(&mut self, collection: &str, documents: Vec<Document>) -> Result<()> {
        let rows = self.collection_mut(collection)?;
        if let Some(doc) = documents.iter().find(|doc| !rows.contains_key(&doc.id())) {
            return Err(NovaError::NotFound(format!("document {}", doc.id())));
        }
        rows.extend(documents.into_iter().map(|doc| (doc.id(), doc)));
        Ok(())
    }
    fn delete_many(&mut self, collection: &str, ids: Vec<NovaId>) -> Result<()> {
        let rows = self.collection_mut(collection)?;
        if let Some(id) = ids.iter().find(|id| !rows.contains_key(id)) {
            return Err(NovaError::NotFound(format!("document {id}")));
        }
        for id in ids {
            rows.remove(&id);
        }
        Ok(())
    }
    fn collection_counts(&self) -> Option<Vec<(String, usize)>> {
        Some(
            self.collections
                .iter()
                .map(|(name, docs)| (name.clone(), docs.len()))
                .collect(),
        )
    }

    fn scan(&mut self, collection: &str) -> Result<Vec<Document>> {
        let documents = self
            .collections
            .get(collection)
            .ok_or_else(|| NovaError::NotFound(format!("collection {collection:?}")))?;
        Ok(documents.values().cloned().collect())
    }

    fn insert(&mut self, collection: &str, document: Document) -> Result<NovaId> {
        let documents = self.collection_mut(collection)?;
        let id = document.id();
        if documents.contains_key(&id) {
            return Err(NovaError::AlreadyExists(format!("document {id}")));
        }
        documents.insert(id, document);
        Ok(id)
    }

    fn replace(&mut self, collection: &str, document: Document) -> Result<()> {
        let documents = self.collection_mut(collection)?;
        let id = document.id();
        if !documents.contains_key(&id) {
            return Err(NovaError::NotFound(format!("document {id}")));
        }
        documents.insert(id, document);
        Ok(())
    }

    fn delete(&mut self, collection: &str, id: NovaId) -> Result<()> {
        if self.collection_mut(collection)?.remove(&id).is_none() {
            return Err(NovaError::NotFound(format!("document {id}")));
        }
        Ok(())
    }

    fn create_collection(&mut self, name: &str) -> Result<()> {
        if self.collections.contains_key(name) {
            return Err(NovaError::AlreadyExists(format!("collection {name:?}")));
        }
        self.collections.insert(name.to_owned(), BTreeMap::new());
        Ok(())
    }

    fn drop_collection(&mut self, name: &str) -> Result<()> {
        if self.collections.remove(name).is_none() {
            return Err(NovaError::NotFound(format!("collection {name:?}")));
        }
        Ok(())
    }
}
