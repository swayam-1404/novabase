use nova_planner::{AccessPath, KeyRange, RangeDirection};
use std::cmp::Reverse;
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet, BinaryHeap};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::time::Instant;

use nova_core::{
    error::{NovaError, Result},
    Document, NovaId, NovaValue,
};
use nova_index::{IndexDefinition, IndexKey};

use crate::{ExecutionBackend, MemoryBackend};

type Rows = BTreeMap<NovaId, Document>;

pub(crate) struct Index {
    pub(crate) definition: IndexDefinition,
    path: String,
    keys: BTreeMap<IndexKey, IndexIds>,
    kinds: [usize; 4],
}

// High-cardinality indexes commonly have one ID per key. Store it inline.
enum IndexIds {
    One(NovaId),
    Many(BTreeSet<NovaId>),
}

impl IndexIds {
    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(set) => set.len(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = &NovaId> {
        let (one, many) = match self {
            Self::One(id) => (Some(id), None),
            Self::Many(set) => (None, Some(set)),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }

    fn insert(&mut self, id: NovaId) -> bool {
        match self {
            Self::One(first) if *first == id => false,
            Self::One(first) => {
                *self = Self::Many(BTreeSet::from([*first, id]));
                true
            }
            Self::Many(ids) => ids.insert(id),
        }
    }
}

#[derive(Default)]
pub(crate) struct DatabaseState {
    pub(crate) data: MemoryBackend,
    pub(crate) indexes: BTreeMap<String, Index>,
    pub(crate) receipts: BTreeMap<NovaId, (String, String)>,
}

fn kind(key: &IndexKey) -> usize {
    match key {
        IndexKey::Int64(_) => 0,
        IndexKey::Float64(_) => 1,
        IndexKey::String(_) => 2,
        IndexKey::NovaId(_) => 3,
    }
}

impl Index {
    fn buckets<'a>(&'a self, bounds: &'a KeyRange) -> impl Iterator<Item = &'a IndexIds> {
        (!bounds.is_empty())
            .then(|| {
                self.keys
                    .range((bounds.lower.as_ref(), bounds.upper.as_ref()))
            })
            .into_iter()
            .flatten()
            .map(|(_, ids)| ids)
    }

    fn supports(&self, rows: usize, bounds: &KeyRange) -> bool {
        [&bounds.lower, &bounds.upper]
            .iter()
            .all(|bound| match bound {
                Unbounded => true,
                // Old page files can contain noncanonical NaNs. The index puts
                // every NaN at the same key, but an ordered predicate does not.
                Included(key @ IndexKey::Float64(_)) | Excluded(key @ IndexKey::Float64(_)) => {
                    self.kinds[kind(key)] == rows
                        && !self.keys.contains_key(&IndexKey::float64(f64::NAN))
                }
                Included(key) | Excluded(key) => self.kinds[kind(key)] == rows,
            })
    }

    fn equal_buckets(&self, key: &IndexKey) -> impl Iterator<Item = &IndexIds> {
        let opposite = match key {
            IndexKey::Float64(value) if value.get() == 0.0 => {
                self.keys.get(&IndexKey::float64(-value.get()))
            }
            _ => None,
        };
        self.keys.get(key).into_iter().chain(opposite)
    }

    fn key(&self, document: &Document) -> Result<Option<IndexKey>> {
        if self.path == "_id" {
            return Ok(Some(IndexKey::NovaId(document.id())));
        }
        match document.lookup(&self.path) {
            None | Some(NovaValue::Null) => Ok(None),
            Some(value) => IndexKey::try_from(value).map(Some),
        }
    }

    fn add(&mut self, key: IndexKey, id: NovaId) {
        let kind = kind(&key);
        let inserted = match self.keys.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(IndexIds::One(id));
                true
            }
            Entry::Occupied(mut entry) => entry.get_mut().insert(id),
        };
        if inserted {
            self.kinds[kind] += 1;
        }
    }

    fn remove(&mut self, key: &IndexKey, id: NovaId) {
        let Some(entry) = self.keys.get_mut(key) else {
            return;
        };
        match entry {
            IndexIds::One(only) if *only == id => {
                self.keys.remove(key);
            }
            IndexIds::Many(ids) => {
                if !ids.remove(&id) {
                    return;
                }
                if let Some(first) = ids.first().copied().filter(|_| ids.len() == 1) {
                    *entry = IndexIds::One(first);
                }
            }
            IndexIds::One(_) => return,
        }
        self.kinds[kind(key)] -= 1;
    }
}

impl DatabaseState {
    pub(crate) fn rows(&self, collection: &str) -> Result<&Rows> {
        self.data
            .collections
            .get(collection)
            .ok_or_else(|| missing("collection", collection))
    }

    pub(crate) fn build_index(&self, definition: IndexDefinition) -> Result<Index> {
        if self.indexes.contains_key(&definition.name) {
            return Err(NovaError::AlreadyExists(format!(
                "index {:?}",
                definition.name
            )));
        }
        let mut index = Index {
            path: definition.field.join("."),
            definition,
            keys: BTreeMap::new(),
            kinds: [0; 4],
        };
        for doc in self.rows(&index.definition.collection)?.values() {
            if let Some(key) = index.key(doc)? {
                index.add(key, doc.id());
            }
        }
        Ok(index)
    }

    fn inferred_keys(
        &self,
        collection: &str,
        document: &Document,
    ) -> Result<Vec<(String, IndexKey)>> {
        self.indexes
            .iter()
            .filter(|(_, idx)| idx.definition.collection == collection)
            .filter_map(|(name, idx)| {
                idx.key(document)
                    .transpose()
                    .map(|key| key.map(|key| (name.clone(), key)))
            })
            .collect()
    }

    pub(crate) fn replace_doc(
        &mut self,
        collection: &str,
        id: NovaId,
        new: Option<Document>,
    ) -> Result<()> {
        let old = self.rows(collection)?.get(&id);
        let before = old
            .map(|d| self.inferred_keys(collection, d))
            .transpose()?
            .unwrap_or_default();
        let after = new
            .as_ref()
            .map(|d| self.inferred_keys(collection, d))
            .transpose()?
            .unwrap_or_default();
        let rows = self
            .data
            .collections
            .get_mut(collection)
            .ok_or_else(|| missing("collection", collection))?;
        if let Some(doc) = new {
            rows.insert(id, doc);
        } else {
            rows.remove(&id);
        }
        if before != after {
            for (name, key) in before {
                self.indexes
                    .get_mut(&name)
                    .ok_or_else(|| missing("index", &name))?
                    .remove(&key, id);
            }
            for (name, key) in after {
                self.indexes
                    .get_mut(&name)
                    .ok_or_else(|| missing("index", &name))?
                    .add(key, id);
            }
        }
        Ok(())
    }
}

fn missing(kind: &str, name: &str) -> NovaError {
    NovaError::NotFound(format!("{kind} {name:?}"))
}

pub(crate) fn record(kind: &str, collection: &str) -> Document {
    let mut record = Document::new(NovaId::new(0, [0; 8]));
    record.insert("kind", kind.into());
    record.insert("collection", collection.into());
    record
}

pub(crate) fn receipt_record(key: NovaId, fingerprint: &str, response: &str) -> Document {
    let mut record = record("receipt", "");
    record.insert("id", NovaValue::NovaId(key));
    record.insert("fingerprint", fingerprint.into());
    record.insert("response", response.into());
    record
}

pub(crate) fn index_record(definition: &IndexDefinition) -> Document {
    let mut r = record("index", &definition.collection);
    r.insert("name", definition.name.clone().into());
    r.insert(
        "field",
        NovaValue::Array(
            definition
                .field
                .iter()
                .cloned()
                .map(NovaValue::String)
                .collect(),
        ),
    );
    r
}

pub(crate) fn string_field<'a>(document: &'a Document, key: &str) -> Result<&'a str> {
    match document.get(key) {
        Some(NovaValue::String(text)) => Ok(text),
        _ => Err(NovaError::Corruption(format!(
            "invalid durable field {key}"
        ))),
    }
}

pub(crate) fn decode_index(record: &Document, collection: String) -> Result<IndexDefinition> {
    let Some(NovaValue::Array(path)) = record.get("field") else {
        return Err(NovaError::Corruption("missing index path".into()));
    };
    let field = path
        .iter()
        .map(|value| match value {
            NovaValue::String(s) => Ok(s.clone()),
            _ => Err(NovaError::Corruption("invalid path segment".into())),
        })
        .collect::<Result<Vec<_>>>()?;
    if field.is_empty() {
        return Err(NovaError::Corruption("empty index path".into()));
    }
    Ok(IndexDefinition {
        name: string_field(record, "name")?.to_owned(),
        collection,
        field,
    })
}

impl DatabaseState {
    pub(crate) fn apply(&mut self, mut r: Document) -> Result<()> {
        let collection = string_field(&r, "collection")?.to_owned();
        match string_field(&r, "kind")? {
            "collection" => self.data.create_collection(&collection),
            "drop_collection" => {
                self.data.drop_collection(&collection)?;
                self.indexes
                    .retain(|_, i| i.definition.collection != collection);
                Ok(())
            }
            "insert" | "document" | "replace" => {
                let must_exist = string_field(&r, "kind")? == "replace";
                let Some(NovaValue::Document(doc)) = r.remove("value") else {
                    return Err(NovaError::Corruption("missing WAL document".into()));
                };
                let id = doc.id();
                if self.rows(&collection)?.contains_key(&id) != must_exist {
                    return Err(NovaError::Corruption(
                        "WAL document existence mismatch".into(),
                    ));
                }
                self.replace_doc(&collection, id, Some(doc))
            }
            "delete" => {
                let Some(NovaValue::NovaId(id)) = r.get("id") else {
                    return Err(NovaError::Corruption("missing WAL document id".into()));
                };
                if !self.rows(&collection)?.contains_key(id) {
                    return Err(NovaError::Corruption(
                        "WAL deletion refers to missing document".into(),
                    ));
                }
                self.replace_doc(&collection, *id, None)
            }
            "index" => {
                let index = self.build_index(decode_index(&r, collection)?)?;
                self.indexes.insert(index.definition.name.clone(), index);
                Ok(())
            }
            "receipt" => {
                let Some(NovaValue::NovaId(key)) = r.get("id") else {
                    return Err(NovaError::Corruption("missing receipt id".into()));
                };
                let fingerprint = string_field(&r, "fingerprint")?.to_owned();
                let response = string_field(&r, "response")?.to_owned();
                if self
                    .receipts
                    .insert(*key, (fingerprint, response))
                    .is_some()
                {
                    return Err(NovaError::Corruption("duplicate receipt id".into()));
                }
                Ok(())
            }
            "drop_index" => {
                let name = string_field(&r, "name")?;
                self.indexes
                    .remove(name)
                    .ok_or_else(|| missing("index", name))?;
                Ok(())
            }
            _ => Err(NovaError::Corruption("unknown WAL operation".into())),
        }
    }
}

/// The executor works against an immutable view and accumulates a transaction.
/// No collection or index changes until the whole transaction is durable.
pub(crate) struct Staged<'a> {
    pub(crate) state: &'a DatabaseState,
    pub(crate) records: Vec<Document>,
    pub(crate) built_index: Option<Index>,
    inserted: BTreeSet<NovaId>,
    pub(crate) deadline: Option<Instant>,
}

impl<'a> Staged<'a> {
    pub(crate) fn new(state: &'a DatabaseState) -> Self {
        Self {
            state,
            records: Vec::new(),
            built_index: None,
            inserted: BTreeSet::new(),
            deadline: None,
        }
    }

    pub(crate) fn check_deadline(&self) -> Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(NovaError::Timeout);
        }
        Ok(())
    }

    fn check_size(&self, count: usize) -> Result<()> {
        self.check_deadline()?;
        if count > self.materialized_limit() {
            return Err(NovaError::InvalidArgument(
                "query exceeds document budget; narrow the filter".into(),
            ));
        }
        Ok(())
    }

    fn visit_buckets<'keys>(
        &self,
        rows: &Rows,
        buckets: impl Iterator<Item = &'keys IndexIds>,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<()> {
        // A merge preserves the collection's ID order without buffering matching rows.
        let mut heads = BinaryHeap::new();
        let mut cursors = Vec::new();
        for bucket in buckets {
            self.check_deadline()?;
            let mut cursor = bucket.iter().copied();
            if let Some(id) = cursor.next() {
                heads.push(Reverse((id, cursors.len())));
                cursors.push(cursor);
            }
        }
        while let Some(Reverse((id, position))) = heads.pop() {
            self.check_deadline()?;
            let document = rows
                .get(&id)
                .ok_or_else(|| NovaError::Corruption("index points at missing document".into()))?;
            if !visitor(document)? {
                break;
            }
            if let Some(next) = cursors[position].next() {
                heads.push(Reverse((next, position)));
            }
        }
        Ok(())
    }

    fn document(&mut self, collection: &str, doc: Document, replace: bool) -> Result<NovaId> {
        self.check_deadline()?;
        let id = doc.id();
        let exists = self.state.rows(collection)?.contains_key(&id);
        if replace && !exists {
            return Err(missing("document", &id.to_string()));
        }
        if !replace && (exists || !self.inserted.insert(id)) {
            return Err(NovaError::AlreadyExists(format!("document {id}")));
        }
        for index in self
            .state
            .indexes
            .values()
            .filter(|i| i.definition.collection == collection)
        {
            index.key(&doc)?;
        }
        let mut r = record(if replace { "replace" } else { "insert" }, collection);
        r.insert("value", NovaValue::Document(doc));
        self.records.push(r);
        Ok(id)
    }
}

impl ExecutionBackend for Staged<'_> {
    fn collection_size(&self, collection: &str) -> Option<usize> {
        self.state.data.collection_len(collection)
    }

    fn estimate(&self, access: &AccessPath) -> Option<usize> {
        if let AccessPath::IndexScan { index, key, .. } = access {
            // Exact bucket cardinalities include both floating point zero keys.
            return Some(
                self.state
                    .indexes
                    .get(index)?
                    .equal_buckets(key)
                    .map(IndexIds::len)
                    .sum(),
            );
        }
        let (collection, index, bounds) = index_range(access)?;
        let index = self.state.indexes.get(index)?;
        let rows = self.collection_size(collection)?;
        if !index.supports(rows, &bounds) {
            return None;
        }
        let mut matches = 0usize;
        for (position, bucket) in index.buckets(&bounds).enumerate() {
            matches = matches.saturating_add(bucket.len());
            if position >= 2048 || matches > rows / 4 {
                // This path is already too expensive. Avoid walking every key to plan it.
                return Some(rows);
            }
        }
        Some(matches)
    }

    fn check_work(&self) -> Result<()> {
        self.check_deadline()
    }

    fn visit_access(
        &mut self,
        access: &AccessPath,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<bool> {
        if let AccessPath::PrimaryKey { collection, id } = access {
            self.check_deadline()?;
            if let Some(doc) = self.state.rows(collection)?.get(id) {
                visitor(doc)?;
            }
            return Ok(true);
        }
        if let AccessPath::IndexScan {
            collection,
            index,
            key,
        } = access
        {
            let index = self
                .state
                .indexes
                .get(index)
                .ok_or_else(|| missing("index", index))?;
            self.visit_buckets(
                self.state.rows(collection)?,
                index.equal_buckets(key),
                visitor,
            )?;
            return Ok(true);
        }
        let Some((collection, index, bounds)) = index_range(access) else {
            return Ok(false);
        };
        let rows = self.state.rows(collection)?;
        let index = self
            .state
            .indexes
            .get(index)
            .ok_or_else(|| missing("index", index))?;
        if !index.supports(rows.len(), &bounds) {
            return Ok(false);
        }
        self.visit_buckets(rows, index.buckets(&bounds), visitor)?;
        Ok(true)
    }

    fn materialized_limit(&self) -> usize {
        if self.deadline.is_some() {
            65_536
        } else {
            usize::MAX
        }
    }
    fn get_document(&mut self, collection: &str, id: NovaId) -> Result<Option<Document>> {
        Ok(self.state.rows(collection)?.get(&id).cloned())
    }
    fn visit(
        &mut self,
        collection: &str,
        visitor: &mut dyn FnMut(&Document) -> Result<bool>,
    ) -> Result<()> {
        for doc in self.state.rows(collection)?.values() {
            self.check_deadline()?;
            if !visitor(doc)? {
                break;
            }
        }
        Ok(())
    }
    fn replace_many(&mut self, collection: &str, documents: Vec<Document>) -> Result<()> {
        for document in documents {
            self.replace(collection, document)?;
        }
        Ok(())
    }
    fn delete_many(&mut self, collection: &str, ids: Vec<NovaId>) -> Result<()> {
        for id in ids {
            self.delete(collection, id)?;
        }
        Ok(())
    }
    fn scan(&mut self, collection: &str) -> Result<Vec<Document>> {
        let rows = self.state.rows(collection)?;
        self.check_size(rows.len())?;
        Ok(rows.values().cloned().collect())
    }

    fn scan_index(
        &mut self,
        collection: &str,
        index: &str,
        key: &IndexKey,
    ) -> Result<Vec<Document>> {
        let index = self
            .state
            .indexes
            .get(index)
            .ok_or_else(|| missing("index", index))?;
        let rows = self.state.rows(collection)?;
        let matching = index.keys.get(key);
        self.check_size(matching.map_or(0, IndexIds::len))?;
        let keys = matching.into_iter().flat_map(IndexIds::iter);
        if let IndexKey::Float64(value) = key {
            if value.get() == 0.0 {
                let opposite = IndexKey::float64(-value.get());
                let ids = keys
                    .chain(
                        index
                            .keys
                            .get(&opposite)
                            .into_iter()
                            .flat_map(IndexIds::iter),
                    )
                    .copied()
                    .collect::<BTreeSet<_>>();
                self.check_size(ids.len())?;
                return rows_for_ids(rows, ids.into_iter());
            }
        }
        rows_for_ids(rows, keys.copied())
    }

    fn scan_range(
        &mut self,
        collection: &str,
        index: &str,
        key: &IndexKey,
        direction: RangeDirection,
    ) -> Result<Option<Vec<Document>>> {
        let index = self
            .state
            .indexes
            .get(index)
            .ok_or_else(|| missing("index", index))?;
        let rows = self.state.rows(collection)?;
        // Ordered comparisons on missing or mixed values raise a query error.
        if index.kinds[kind(key)] != rows.len() {
            return Ok(None);
        }
        let bounds = match direction {
            RangeDirection::Less => (Unbounded, Excluded(key)),
            RangeDirection::LessEqual => (Unbounded, Included(key)),
            RangeDirection::Greater => (Excluded(key), Unbounded),
            RangeDirection::GreaterEqual => (Included(key), Unbounded),
        };
        let mut ids = BTreeSet::new();
        for (_, matches) in index.keys.range(bounds) {
            self.check_size(ids.len().saturating_add(matches.len()))?;
            ids.extend(matches.iter().copied());
        }
        rows_for_ids(rows, ids.into_iter()).map(Some)
    }

    fn index_definitions(&self) -> Vec<IndexDefinition> {
        self.state
            .indexes
            .values()
            .map(|i| i.definition.clone())
            .collect()
    }

    fn insert(&mut self, collection: &str, document: Document) -> Result<NovaId> {
        self.document(collection, document, false)
    }

    fn replace(&mut self, collection: &str, document: Document) -> Result<()> {
        self.document(collection, document, true).map(|_| ())
    }

    fn delete(&mut self, collection: &str, id: NovaId) -> Result<()> {
        if !self.state.rows(collection)?.contains_key(&id) {
            return Err(missing("document", &id.to_string()));
        }
        let mut r = record("delete", collection);
        r.insert("id", NovaValue::NovaId(id));
        self.records.push(r);
        Ok(())
    }

    fn create_collection(&mut self, name: &str) -> Result<()> {
        if self.state.data.collections.contains_key(name) {
            return Err(NovaError::AlreadyExists(format!("collection {name:?}")));
        }
        self.records.push(record("collection", name));
        Ok(())
    }

    fn drop_collection(&mut self, name: &str) -> Result<()> {
        self.state.rows(name)?;
        self.records.push(record("drop_collection", name));
        Ok(())
    }

    fn create_index(&mut self, name: &str, collection: &str, field: &[String]) -> Result<()> {
        let definition = IndexDefinition {
            name: name.to_owned(),
            collection: collection.to_owned(),
            field: field.to_vec(),
        };
        let index = self.state.build_index(definition)?;
        self.records.push(index_record(&index.definition));
        self.built_index = Some(index);
        Ok(())
    }

    fn drop_index(&mut self, name: &str) -> Result<()> {
        let index = self
            .state
            .indexes
            .get(name)
            .ok_or_else(|| missing("index", name))?;
        let mut r = record("drop_index", &index.definition.collection);
        r.insert("name", name.into());
        self.records.push(r);
        Ok(())
    }
}

fn index_range(access: &AccessPath) -> Option<(&str, &str, KeyRange)> {
    match access {
        AccessPath::IndexRange {
            collection,
            index,
            key,
            direction,
        } => Some((
            collection,
            index,
            KeyRange::from_comparison(key.clone(), *direction),
        )),
        AccessPath::IndexInterval {
            collection,
            index,
            bounds,
        } => Some((collection, index, bounds.clone())),
        _ => None,
    }
}

fn rows_for_ids(rows: &Rows, ids: impl Iterator<Item = NovaId>) -> Result<Vec<Document>> {
    ids.map(|id| {
        rows.get(&id)
            .cloned()
            .ok_or_else(|| NovaError::Corruption("index points at missing document".into()))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_query::parse;
    use std::time::Duration;

    fn state(count: u64) -> DatabaseState {
        let mut db = DatabaseState::default();
        db.data.create_collection("bench").unwrap();
        for number in 0..count {
            let mut row = Document::new(NovaId::new(number, [0; 8]));
            let number = i64::try_from(number).unwrap();
            row.insert("seq", number.into());
            row.insert("bucket", (number % 100).into());
            db.data.insert("bench", row).unwrap();
        }
        db
    }

    fn index(db: &mut DatabaseState, field: &str) {
        let definition = IndexDefinition {
            name: field.into(),
            collection: "bench".into(),
            field: vec![field.into()],
        };
        let index = db.build_index(definition).unwrap();
        db.indexes.insert(field.into(), index);
    }

    fn run(stage: &mut Staged<'_>, query: &str) -> Result<crate::ExecutionResult> {
        crate::execute(&parse(query).unwrap(), stage)
    }

    #[test]
    fn large_mutations_budget_retained_rows_and_honor_cancellation() {
        use crate::ExecutionResult::{Deleted, Updated};
        let db = state(66_000);
        let mut stage = Staged::new(&db);
        stage.deadline = Some(Instant::now() + Duration::from_secs(20));
        assert_eq!(
            run(&mut stage, "bench.update {seq == 65999} | set bucket = 5").unwrap(),
            Updated(1)
        );
        assert_eq!(
            run(&mut stage, "bench.delete {} | limit 2").unwrap(),
            Deleted(2)
        );
        assert_eq!(stage.records.len(), 3);
        let mut stage = Staged::new(&db);
        stage.deadline = Some(Instant::now() + Duration::from_secs(20));
        assert!(run(&mut stage, "bench.delete {}").is_err());
        assert_eq!(stage.records.len(), 0);
        stage.deadline = Some(Instant::now());
        assert!(matches!(
            run(&mut stage, "bench.delete {} | limit 1"),
            Err(NovaError::Timeout)
        ));
        assert_eq!(stage.records.len(), 0);
    }

    #[test]
    fn compound_index_preserves_order_and_left_to_right_errors() {
        use crate::ExecutionResult::Explained;
        let mut db = state(400);
        let predicate = "bench.get { 390 <= seq and seq < 395 and bucket >= 90 } | limit 3";
        let expected = run(&mut Staged::new(&db), predicate).unwrap();
        index(&mut db, "seq");
        index(&mut db, "bucket");
        let mut stage = Staged::new(&db);
        let Explained(plan) = run(&mut stage, &format!("explain {predicate}")).unwrap() else {
            panic!("expected plan")
        };
        assert!(plan.contains("IndexInterval(bench, seq"));
        assert_eq!(run(&mut stage, predicate).unwrap(), expected);
        let Explained(plan) = run(
            &mut stage,
            "explain bench.get { seq >= 0 and bucket == 81 }",
        )
        .unwrap() else {
            panic!("expected plan")
        };
        assert!(plan.contains("IndexScan(bench, bucket"));
        let Explained(plan) = run(&mut stage, "explain bench.get { seq >= 1 }").unwrap() else {
            panic!("expected plan")
        };
        assert!(plan.contains("CollectionScan"));
        assert!(run(&mut stage, "bench.get { 1 / bucket > 0 and seq == 1 }").is_err());
        assert!(run(&mut stage, "bench.get { seq == 1 and 1 / bucket > 0 }").is_ok());
        let result = run(
            &mut stage,
            "bench.get { seq > 500 and seq < 300 } | limit 1",
        )
        .unwrap();
        assert!(matches!(result, crate::ExecutionResult::Documents(rows) if rows.is_empty()));
        let mut malformed = Document::new(NovaId::new(401, [0; 8]));
        malformed.insert("bucket", 1_i64.into());
        db.data.insert("bench", malformed).unwrap();
        assert!(run(&mut Staged::new(&db), "bench.get { seq >= 0 } | limit 1").is_err());
    }

    #[test]
    fn legacy_nan_preserves_scan_ordering_under_a_float_index() {
        let mut db = DatabaseState::default();
        db.data.create_collection("bench").unwrap();
        for id in 0_u32..400 {
            let mut row = Document::new(NovaId::new(u64::from(id), [0; 8]));
            let value = if id == 0 { -f64::NAN } else { f64::from(id) };
            row.insert("score", NovaValue::Float64(value));
            db.data.insert("bench", row).unwrap();
        }
        let predicate = "bench.get { score < 0.0 } | project _id";
        let expected = run(&mut Staged::new(&db), predicate).unwrap();
        assert!(matches!(&expected, crate::ExecutionResult::Documents(rows) if rows.len() == 1));
        index(&mut db, "score");
        assert_eq!(run(&mut Staged::new(&db), predicate).unwrap(), expected);
    }
}
