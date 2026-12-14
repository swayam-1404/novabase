use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use nova_core::{Document, NovaId, NovaValue};
use nova_executor::{execute, ExecutionBackend, ExecutionResult, IndexedBackend, MemoryBackend};
use nova_index::{IndexCatalog, IndexKey};
use nova_query::parse;
use novadb_audit_harness::{emit, json_bool, json_string, temp_dir};

fn id(value: u64) -> NovaId {
    NovaId::new(value, [value as u8; 8])
}

fn doc(seed: u64, score: i64) -> Document {
    let mut document = Document::new(id(seed));
    document.insert("name", format!("doc-{seed}").into());
    document.insert("score", score.into());
    document
}

struct FailingBackend {
    inner: MemoryBackend,
    replace_calls: usize,
    delete_calls: usize,
    fail_replace_at: usize,
    fail_delete_at: usize,
}

impl FailingBackend {
    fn new(fail_replace_at: usize, fail_delete_at: usize) -> Self {
        Self {
            inner: MemoryBackend::new(),
            replace_calls: 0,
            delete_calls: 0,
            fail_replace_at,
            fail_delete_at,
        }
    }
}

impl ExecutionBackend for FailingBackend {
    fn scan(&mut self, collection: &str) -> nova_core::error::Result<Vec<Document>> {
        self.inner.scan(collection)
    }

    fn insert(&mut self, collection: &str, document: Document) -> nova_core::error::Result<NovaId> {
        self.inner.insert(collection, document)
    }

    fn replace(&mut self, collection: &str, document: Document) -> nova_core::error::Result<()> {
        self.replace_calls += 1;
        if self.replace_calls == self.fail_replace_at {
            return Err(nova_core::error::NovaError::Internal(
                "injected replace failure".to_owned(),
            ));
        }
        self.inner.replace(collection, document)
    }

    fn delete(&mut self, collection: &str, id: NovaId) -> nova_core::error::Result<()> {
        self.delete_calls += 1;
        if self.delete_calls == self.fail_delete_at {
            return Err(nova_core::error::NovaError::Internal(
                "injected delete failure".to_owned(),
            ));
        }
        self.inner.delete(collection, id)
    }

    fn create_collection(&mut self, name: &str) -> nova_core::error::Result<()> {
        self.inner.create_collection(name)
    }

    fn drop_collection(&mut self, name: &str) -> nova_core::error::Result<()> {
        self.inner.drop_collection(name)
    }
}

struct CountingBackend {
    inner: MemoryBackend,
    scan_calls: Arc<AtomicUsize>,
    scanned_documents: Arc<AtomicUsize>,
    get_many_calls: Arc<AtomicUsize>,
    fetched_documents: Arc<AtomicUsize>,
}

impl CountingBackend {
    fn new() -> Self {
        Self {
            inner: MemoryBackend::new(),
            scan_calls: Arc::new(AtomicUsize::new(0)),
            scanned_documents: Arc::new(AtomicUsize::new(0)),
            get_many_calls: Arc::new(AtomicUsize::new(0)),
            fetched_documents: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl ExecutionBackend for CountingBackend {
    fn scan(&mut self, collection: &str) -> nova_core::error::Result<Vec<Document>> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        let documents = self.inner.scan(collection)?;
        self.scanned_documents
            .fetch_add(documents.len(), Ordering::SeqCst);
        Ok(documents)
    }

    fn get_many(
        &mut self,
        collection: &str,
        ids: &std::collections::BTreeSet<NovaId>,
    ) -> nova_core::error::Result<Vec<Document>> {
        self.get_many_calls.fetch_add(1, Ordering::SeqCst);
        self.fetched_documents
            .fetch_add(ids.len(), Ordering::SeqCst);
        self.inner.get_many(collection, ids)
    }

    fn insert(&mut self, collection: &str, document: Document) -> nova_core::error::Result<NovaId> {
        self.inner.insert(collection, document)
    }

    fn replace(&mut self, collection: &str, document: Document) -> nova_core::error::Result<()> {
        self.inner.replace(collection, document)
    }

    fn delete(&mut self, collection: &str, id: NovaId) -> nova_core::error::Result<()> {
        self.inner.delete(collection, id)
    }

    fn create_collection(&mut self, name: &str) -> nova_core::error::Result<()> {
        self.inner.create_collection(name)
    }

    fn drop_collection(&mut self, name: &str) -> nova_core::error::Result<()> {
        self.inner.drop_collection(name)
    }
}

fn record(name: &str, passed: bool, expected: &str, actual: &str) {
    emit(&[
        ("suite", json_string("atomicity-and-index")),
        ("case", json_string(name)),
        ("passed", json_bool(passed)),
        ("expected", json_string(expected)),
        ("actual", json_string(actual)),
    ]);
}

fn main() {
    // 1. A replacement failure rolls the whole statement back.
    let mut backend = FailingBackend::new(2, usize::MAX);
    backend.create_collection("c").unwrap();
    for seed in 1..=3 {
        backend.insert("c", doc(seed, seed as i64)).unwrap();
    }
    let result = execute(&parse("c.update {} | set x = 1").unwrap(), &mut backend);
    let documents = backend.scan("c").unwrap();
    let updated = documents
        .iter()
        .filter(|document| document.get("x") == Some(&NovaValue::Int64(1)))
        .count();
    record(
        "update-failure-is-atomic",
        result.is_err() && updated == 0 && documents.len() == 3,
        "error; no document updated and all 3 documents retained",
        &format!(
            "result={result:?}; updated={updated}; documents={}",
            documents.len()
        ),
    );

    // 2. A delete failure rolls the whole statement back.
    let mut backend = FailingBackend::new(usize::MAX, 2);
    backend.create_collection("c").unwrap();
    for seed in 1..=3 {
        backend.insert("c", doc(seed, seed as i64)).unwrap();
    }
    let result = execute(&parse("c.delete {}").unwrap(), &mut backend);
    let remaining = backend.scan("c").unwrap().len();
    record(
        "delete-failure-is-atomic",
        result.is_err() && remaining == 3,
        "error; no document deleted and all 3 documents retained",
        &format!("result={result:?}; remaining={remaining}"),
    );

    // 3. Index update failure rolls the data mutation back instead of leaving
    //    the data store and index contents divergent.
    let directory = temp_dir("index-atomicity");
    let mut backend = IndexedBackend::open(CountingBackend::new(), &directory).unwrap();
    backend.create_collection("c").unwrap();
    execute(
        &parse("create index by_score on c (score)").unwrap(),
        &mut backend,
    )
    .unwrap();
    execute(
        &parse("c.insert { name: \"first\", score: 1 }").unwrap(),
        &mut backend,
    )
    .unwrap();
    // A directory in the temporary file's place makes sync fail on both
    // Windows and Unix without changing the existing index snapshot.
    let blocked_path = directory.join("by_score.nvix.tmp");
    fs::create_dir(&blocked_path).unwrap();
    let inserted = execute(
        &parse("c.insert { name: \"second\", score: 2 }").unwrap(),
        &mut backend,
    );
    let inner_count = backend.scan("c").map_or(0, |docs| docs.len());
    let in_memory_lookup = backend
        .indexes()
        .lookup("by_score", &IndexKey::Int64(2))
        .unwrap()
        .len();
    fs::remove_dir(&blocked_path).unwrap();
    drop(backend);
    let reopened = IndexCatalog::open(&directory).unwrap();
    let durable_lookup = reopened
        .lookup("by_score", &IndexKey::Int64(2))
        .unwrap()
        .len();
    record(
        "index-failure-rolls-back",
        inserted.is_err() && inner_count == 1 && in_memory_lookup == 0 && durable_lookup == 0,
        "insert error; data store has 1 doc; in-memory index has 0; durable index has 0",
        &format!(
            "inserted={inserted:?}; inner_count={inner_count}; in_memory_lookup={in_memory_lookup}; durable_lookup={durable_lookup}"
        ),
    );
    let _ = fs::remove_dir_all(&directory);

    // 4. A planner-selected index scan resolves ids through the index and fetches
    //    only the matching documents from the backend.
    let directory = temp_dir("index-full-scan");
    let backend = CountingBackend::new();
    let counters = (
        Arc::clone(&backend.scan_calls),
        Arc::clone(&backend.scanned_documents),
        Arc::clone(&backend.get_many_calls),
        Arc::clone(&backend.fetched_documents),
    );
    let mut backend = IndexedBackend::open(backend, &directory).unwrap();
    backend.create_collection("c").unwrap();
    for seed in 0..2_000 {
        execute(
            &parse(&format!("c.insert {{ score: {} }}", seed % 100)).unwrap(),
            &mut backend,
        )
        .unwrap();
    }
    execute(
        &parse("create index by_score on c (score)").unwrap(),
        &mut backend,
    )
    .unwrap();
    for counter in [&counters.0, &counters.1, &counters.2, &counters.3] {
        counter.store(0, Ordering::SeqCst);
    }
    let query = execute(&parse("c.get { score == 42 }").unwrap(), &mut backend).unwrap();
    let returned = match &query {
        ExecutionResult::Documents(documents) => documents.len(),
        _ => 0,
    };
    let scan_calls = counters.0.load(Ordering::SeqCst);
    let scanned = counters.1.load(Ordering::SeqCst);
    let get_many_calls = counters.2.load(Ordering::SeqCst);
    let fetched = counters.3.load(Ordering::SeqCst);
    record(
        "index-scan-fetches-only-matches",
        returned == 20 && get_many_calls == 1 && fetched == 20 && scan_calls == 0 && scanned == 0,
        "index plan should fetch the ~20 matching documents, not scan 2,000",
        &format!(
            "returned={returned}; backend_scan_calls={scan_calls}; scanned={scanned}; get_many_calls={get_many_calls}; fetched={fetched}"
        ),
    );
    let _ = fs::remove_dir_all(&directory);

    // 5. Atomic snapshots: a crash mid-sync leaves an ignored temporary file,
    //    while the previous valid snapshot still opens. A manually truncated live
    //    snapshot is still rejected as corruption.
    let directory = temp_dir("index-atomic-snapshot");
    let path: PathBuf = directory.clone();
    let mut backend = IndexedBackend::open(MemoryBackend::new(), &path).unwrap();
    backend.create_collection("c").unwrap();
    execute(
        &parse("create index by_score on c (score)").unwrap(),
        &mut backend,
    )
    .unwrap();
    execute(&parse("c.insert { score: 1 }").unwrap(), &mut backend).unwrap();
    drop(backend);
    let tree = directory.join("by_score.nvix");
    let mut temporary = tree.clone().into_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    fs::write(&temporary, b"partial snapshot from an interrupted sync").unwrap();
    let reopened = IndexCatalog::open(&directory);
    let recovered = reopened.as_ref().map_or(0, |catalog| {
        catalog
            .lookup("by_score", &IndexKey::Int64(1))
            .unwrap()
            .len()
    });
    record(
        "index-leftover-temp-is-ignored",
        reopened.is_ok() && recovered == 1,
        "an interrupted sync leaves an ignored temporary file and the previous snapshot opens",
        &format!("reopen_ok={}; recovered={recovered}", reopened.is_ok()),
    );
    let _ = fs::remove_file(&temporary);
    let bytes = fs::read(&tree).unwrap();
    fs::write(&tree, &bytes[..bytes.len() / 2]).unwrap();
    let truncated = IndexCatalog::open(&directory);
    record(
        "index-torn-snapshot-is-rejected",
        truncated.is_err(),
        "a manually truncated live snapshot is rejected as corruption",
        &format!("reopen={truncated:?}"),
    );
    let _ = fs::remove_dir_all(&directory);
}
