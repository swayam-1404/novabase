use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Instant;

use nova_core::error::{NovaError, Result};
use nova_core::{Document, NovaId, NovaValue};
use nova_query::{Command, Query};
use nova_storage::{Page, PageId, PageManager};

use crate::durable_state::{
    index_record, receipt_record, record, string_field, DatabaseState, Staged,
};
use crate::journal::Journal;
use crate::{execute, ExecutionBackend, ExecutionResult};

const LEGACY: &str = "database.pages";
const CHECKPOINT: &str = "database.checkpoint.pages";
const PENDING: &str = "database.checkpoint.pending";
const LEGACY_FORMAT: &str = "novadb-snapshot-v1";
const FORMAT: &str = "novadb-checkpoint-v1";

/// A single-writer database with a synchronized logical write-ahead log.
/// Checkpoint pages are published by atomic file replacement, after which the
/// covered WAL prefix is reclaimed. Index contents are derived from the same
/// committed data and definitions.
pub struct PersistentDatabase {
    directory: PathBuf,
    state: DatabaseState,
    journal: Journal,
    poisoned: bool,
    _lock: File,
}

impl PersistentDatabase {
    /// Lists collections without reading document contents.
    #[must_use]
    pub fn collection_counts(&self) -> Vec<(String, usize)> {
        self.state.data.collection_counts().unwrap_or_default()
    }

    /// Opens and recovers a database under an exclusive directory lock.
    ///
    /// # Errors
    /// Returns an error if already open, inaccessible, or corrupt.
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(directory.join("database.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
            NovaError::Storage(format!(
                "cannot lock database directory {}: {error}",
                directory.display()
            ))
        })?;
        remove_pending(&directory)?;
        let checkpoint = directory.join(CHECKPOINT);
        let (mut state, offset) = if checkpoint.try_exists()? {
            read_base(&checkpoint, FORMAT)?
        } else if directory.join(LEGACY).try_exists()? {
            read_base(&directory.join(LEGACY), LEGACY_FORMAT)?
        } else {
            (DatabaseState::default(), 0)
        };
        let mut journal = Journal::open(&directory.join("database.wal"))?;
        journal.replay(offset, |record| state.apply(record))?;
        Ok(Self {
            directory,
            state,
            journal,
            poisoned: false,
            _lock: lock,
        })
    }

    /// Executes one statement. Successful writes are synchronized before publication.
    ///
    /// # Errors
    /// Returns a query or persistence error. An unknown commit outcome requires
    /// reopening the database. The caller must not blindly retry the write.
    pub fn execute(&mut self, query: &Query) -> Result<ExecutionResult> {
        self.execute_before(query, None)
    }

    /// Executes with a work deadline and a bounded number of materialized documents.
    ///
    /// # Errors
    /// Returns the same errors as execute, or a deadline or resource-limit error
    /// before committing. An in-progress durable sync is never interrupted.
    pub fn execute_before(
        &mut self,
        query: &Query,
        deadline: Option<Instant>,
    ) -> Result<ExecutionResult> {
        if query.explain || matches!(query.command, Command::Get { .. }) {
            return self.read_before(query, deadline);
        }
        self.ready()?;
        let mut stage = Staged::new(&self.state);
        stage.deadline = deadline;
        stage.check_deadline()?;
        let result = execute(query, &mut stage)?;
        stage.check_deadline()?;
        let records = stage.records;
        let built_index = stage.built_index;
        self.commit(records, built_index)?;
        Ok(result)
    }

    /// Executes a mutation with a durable receipt and returns its original payload on retry.
    /// The trusted caller supplies a stable, authenticated query fingerprint.
    ///
    /// # Errors
    /// Returns a typed validation or persistence error. Reusing a key with a
    /// different fingerprint is rejected before any write is staged.
    pub fn execute_once(
        &mut self,
        query: &Query,
        key: NovaId,
        fingerprint: &str,
        deadline: Option<Instant>,
    ) -> Result<String> {
        self.ready()?;
        if query.explain || matches!(query.command, Command::Get { .. }) {
            return Err(NovaError::InvalidArgument(
                "durable receipts require a mutation".into(),
            ));
        }
        if let Some((original, response)) = self.state.receipts.get(&key) {
            if fingerprint != original {
                return Err(NovaError::InvalidArgument(
                    "receipt key already used for another operation".into(),
                ));
            }
            return Ok(response.clone());
        }
        if self.state.receipts.len() >= 1_000_000 {
            return Err(NovaError::InvalidState(
                "durable receipt capacity reached".into(),
            ));
        }
        let mut stage = Staged::new(&self.state);
        stage.deadline = deadline;
        stage.check_deadline()?;
        let response = format!("{:?}", execute(query, &mut stage)?);
        stage.check_deadline()?;
        stage
            .records
            .push(receipt_record(key, fingerprint, &response));
        let records = stage.records;
        let index = stage.built_index;
        self.commit(records, index)?;
        Ok(response)
    }

    /// Executes a read-only statement against the current committed view.
    ///
    /// # Errors
    /// Returns a typed query error, or rejects a mutation or a database requiring recovery.
    pub fn read(&self, query: &Query) -> Result<ExecutionResult> {
        self.read_before(query, None)
    }

    /// Reads with a work deadline and materialization limit.
    ///
    /// # Errors
    /// Returns a typed query, deadline or resource-limit error.
    pub fn read_before(&self, query: &Query, deadline: Option<Instant>) -> Result<ExecutionResult> {
        self.ready()?;
        if !query.explain && !matches!(query.command, Command::Get { .. }) {
            return Err(NovaError::InvalidArgument(
                "read requires get or explain".into(),
            ));
        }
        let mut stage = Staged::new(&self.state);
        stage.deadline = deadline;
        stage.check_deadline()?;
        let result = execute(query, &mut stage)?;
        stage.check_deadline()?;
        Ok(result)
    }

    /// Commits up to 10,000 inserts as one transaction and one durable flush.
    ///
    /// # Errors
    /// Returns a validation error without committing partial results. An I/O
    /// failure can leave the commit outcome unknown and requires recovery.
    pub fn insert_batch(&mut self, queries: &[Query]) -> Result<Vec<NovaId>> {
        self.ready()?;
        if queries.is_empty() || queries.len() > 10_000 {
            return Err(NovaError::InvalidArgument(
                "insert batch requires 1 to 10,000 statements".into(),
            ));
        }
        let mut stage = Staged::new(&self.state);
        let mut ids = Vec::with_capacity(queries.len());
        for query in queries {
            if query.explain || !matches!(query.command, Command::Insert { .. }) {
                return Err(NovaError::InvalidArgument(
                    "batch accepts insert statements only".into(),
                ));
            }
            let ExecutionResult::Inserted(id) = execute(query, &mut stage)? else {
                return Err(NovaError::Internal(
                    "insert returned another result type".into(),
                ));
            };
            ids.push(id);
        }
        let records = stage.records;
        self.commit(records, None)?;
        Ok(ids)
    }

    /// Coalesces independent insert requests into one durable flush. Invalid
    /// requests fail individually. Successful responses share a commit point.
    pub fn commit_insert_group(
        &mut self,
        queries: &[(&Query, Instant)],
    ) -> Vec<Result<ExecutionResult>> {
        let mut stage = Staged::new(&self.state);
        let mut results = Vec::with_capacity(queries.len());
        let mut frame = crate::journal::Frame::new();
        for (query, deadline) in queries {
            stage.deadline = Some(*deadline);
            let before = stage.records.len();
            let result = (|| {
                self.ready()?;
                stage.check_deadline()?;
                if query.explain || !matches!(query.command, Command::Insert { .. }) {
                    return Err(NovaError::InvalidArgument(
                        "insert group requires insert statements".into(),
                    ));
                }
                let result = execute(query, &mut stage)?;
                let record = stage
                    .records
                    .last()
                    .ok_or_else(|| NovaError::Internal("insert was not staged".into()))?;
                stage.check_deadline()?;
                frame.push(record)?;
                Ok(result)
            })();
            if result.is_err() {
                stage.records.truncate(before);
            }
            results.push(result);
        }
        let records = stage.records;
        let append = self.journal.append_frame(frame);
        if let Err(error) = self.publish(append, records, None) {
            for result in &mut results {
                if result.is_ok() {
                    *result = Err(NovaError::InvalidState(format!(
                        "commit insert group failed: {error}"
                    )));
                }
            }
        }
        results
    }

    fn ready(&self) -> Result<()> {
        if self.poisoned {
            return Err(NovaError::InvalidState(
                "database requires recovery after an unknown commit outcome".into(),
            ));
        }
        Ok(())
    }

    fn commit(
        &mut self,
        records: Vec<Document>,
        index: Option<crate::durable_state::Index>,
    ) -> Result<()> {
        let append = self.journal.append(&records);
        self.publish(append, records, index)
    }

    fn publish(
        &mut self,
        append: Result<()>,
        records: Vec<Document>,
        index: Option<crate::durable_state::Index>,
    ) -> Result<()> {
        if let Err(error) = append {
            if matches!(error, NovaError::Io(_)) {
                self.poisoned = true;
                return Err(NovaError::InvalidState(format!(
                    "commit outcome unknown, reopen database: {error}"
                )));
            }
            return Err(error);
        }
        let mut pending = records.into_iter();
        if let Some(index) = index {
            // The index creation record is first. Reuse its already validated tree.
            pending.next();
            self.state
                .indexes
                .insert(index.definition.name.clone(), index);
        }
        for record in pending {
            if let Err(error) = self.state.apply(record) {
                self.poisoned = true;
                return Err(NovaError::InvalidState(format!(
                    "commit is durable, reopen database: {error}"
                )));
            }
        }
        Ok(())
    }

    /// Bytes of WAL history retained since the most recent reclamation.
    #[must_use]
    pub fn retained_wal_bytes(&self) -> u64 {
        self.journal.retained_bytes()
    }

    /// Writes a compact page checkpoint and retires the WAL prefix it covers.
    ///
    /// The checkpoint is durably published before any WAL history is dropped.
    /// A crash between the two steps replays from the checkpoint offset against
    /// the untouched log; a crash during reclamation leaves either the old log
    /// or an empty log starting exactly at the checkpoint offset.
    ///
    /// # Errors
    /// Returns a typed page or I/O error. Commits already in the WAL remain valid.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.ready()?;
        remove_pending(&self.directory)?;
        let pending = self.directory.join(PENDING);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let offset = self.journal.end();
        if let Err(error) = self.write_checkpoint(&pending, offset) {
            let _ = remove_pending(&self.directory);
            return Err(error);
        }
        // The checkpoint is durable, so the log prefix up to `offset` is
        // redundant. Rotation is idempotent and never loses a committed record.
        if let Err(error) = self.journal.reclaim(offset) {
            self.poisoned = true;
            return Err(error);
        }
        Ok(())
    }

    fn write_checkpoint(&self, pending: &Path, offset: u64) -> Result<()> {
        let mut writer = CheckpointWriter {
            pages: PageManager::open(pending)?,
            page: Page::new(PageId::new(0)),
        };
        let mut header = Document::new(NovaId::new(0, [0; 8]));
        header.insert("format", FORMAT.into());
        header.insert("offset", offset.to_string().into());
        writer.push(&header)?;
        for (collection, documents) in &self.state.data.collections {
            writer.push(&record("collection", collection))?;
            for doc in documents.values() {
                let mut r = record("insert", collection);
                r.insert("value", NovaValue::Document(doc.clone()));
                writer.push(&r)?;
            }
        }
        for index in self.state.indexes.values() {
            writer.push(&index_record(&index.definition))?;
        }
        for (key, (fingerprint, response)) in &self.state.receipts {
            writer.push(&receipt_record(*key, fingerprint, response))?;
        }
        writer.finish()?;
        fs::rename(pending, self.directory.join(CHECKPOINT))?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

struct CheckpointWriter {
    pages: PageManager,
    page: Page,
}

impl CheckpointWriter {
    fn push(&mut self, record: &Document) -> Result<()> {
        let encoded = nova_nbf::encode(record)?;
        if encoded.len() > self.page.free_space() && !self.page.is_empty() {
            self.pages.append(&self.page)?;
            self.page = Page::new(PageId::new(self.pages.page_count()));
        }
        self.page.insert(&encoded)?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.pages.append(&self.page)?;
        self.pages.sync()
    }
}

fn remove_pending(directory: &Path) -> Result<()> {
    match fs::remove_file(directory.join(PENDING)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_base(path: &Path, format: &str) -> Result<(DatabaseState, u64)> {
    let mut pages = PageManager::open(path)?;
    let mut state = DatabaseState::default();
    let mut offset = None;
    for number in 0..pages.page_count() {
        let page = pages.read(PageId::new(number))?;
        for (_, record) in page.records() {
            let record = nova_nbf::decode(record)?;
            if offset.is_none() {
                if record.id() != NovaId::new(0, [0; 8])
                    || string_field(&record, "format")? != format
                {
                    return Err(NovaError::Corruption(
                        "unsupported database base format".into(),
                    ));
                }
                let value = if format == FORMAT {
                    string_field(&record, "offset")?
                        .parse()
                        .map_err(|_| NovaError::Corruption("invalid checkpoint offset".into()))?
                } else {
                    0
                };
                offset = Some(value);
            } else {
                state.apply(record)?;
            }
        }
    }
    Ok((
        state,
        offset.ok_or_else(|| NovaError::Corruption("missing database base header".into()))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_query::parse;
    use std::io::Write;

    fn run(db: &mut PersistentDatabase, query: &str) -> Result<ExecutionResult> {
        db.execute(&parse(query).unwrap())
    }

    #[test]
    fn checkpoint_then_replay_keeps_documents_indexes_and_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        run(&mut db, "create index by_score on bench (score)").unwrap();
        run(&mut db, "bench.insert {score: 10}").unwrap();
        db.checkpoint().unwrap();
        let ExecutionResult::Inserted(id) = run(&mut db, "bench.insert {score: 11}").unwrap()
        else {
            panic!("insert")
        };
        drop(db);
        fs::write(dir.path().join(PENDING), b"interrupted checkpoint").unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        assert!(!dir.path().join(PENDING).exists());
        let ExecutionResult::Documents(result) = run(&mut db, "bench.get {score == 11}").unwrap()
        else {
            panic!("get")
        };
        assert_eq!(result[0].id(), id);
        db.checkpoint().unwrap();
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .collection_counts(),
            [("bench".into(), 2)]
        );
    }

    #[test]
    fn replay_discards_truncated_tail_and_rejects_complete_corruption() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("database.wal");
        let (first, full) = {
            let mut db = PersistentDatabase::open(directory.path()).unwrap();
            run(&mut db, "create collection bench").unwrap();
            let first = db.journal.end();
            run(&mut db, "bench.insert {score: 42}").unwrap();
            (first, fs::read(&path).unwrap())
        };
        // The live file is a 16-byte header followed by logical frames, so the
        // first logical byte after the retained frame is at file offset 16+first.
        for end in usize::try_from(first).unwrap() + 17..full.len() {
            fs::write(&path, &full[..end]).unwrap();
            let db = PersistentDatabase::open(directory.path()).unwrap();
            assert_eq!(db.collection_counts(), [("bench".into(), 0)]);
            assert_eq!(db.journal.end(), first);
        }
        let mut broken = full;
        *broken.last_mut().unwrap() ^= 1;
        fs::write(&path, broken).unwrap();
        assert!(matches!(
            PersistentDatabase::open(directory.path()),
            Err(NovaError::Corruption(_))
        ));
    }

    #[test]
    fn batch_and_multi_document_update_fail_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        run(&mut db, "create index by_score on bench (score)").unwrap();
        let valid = parse("bench.insert {score: 1}").unwrap();
        let invalid = parse("missing.insert {score: 2}").unwrap();
        let before = db.journal.end();
        assert!(db.insert_batch(&[valid.clone(), invalid]).is_err());
        assert_eq!(db.journal.end(), before);
        db.insert_batch(&[valid, parse("bench.insert {score: 0}").unwrap()])
            .unwrap();
        let all = parse("bench.get {}").unwrap();
        let before = db.read(&all).unwrap();
        assert!(run(&mut db, "bench.update {} | set score = 5 / score").is_err());
        assert_eq!(db.read(&all).unwrap(), before);
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .read(&all)
                .unwrap(),
            before
        );
    }

    #[test]
    fn range_and_equality_preserve_scan_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        for score in ["-0.0", "0.0", "2.0", "7.0"] {
            run(&mut db, &format!("bench.insert {{score: {score}}}")).unwrap();
        }
        let expressions = [
            "bench.get {score == 0.0}",
            "bench.get {score < 7.0}",
            "bench.get {2.0 <= score}",
            "bench.get {score >= 0.0}",
        ];
        let without = expressions.map(|q| run(&mut db, q).unwrap());
        run(&mut db, "create index by_score on bench (score)").unwrap();
        assert_eq!(expressions.map(|q| run(&mut db, q).unwrap()), without);
        run(&mut db, "bench.insert {name: \"missing score\"}").unwrap();
        assert!(run(&mut db, "bench.get {score > 0.0} | limit 1").is_err());
    }

    #[test]
    fn generated_mutations_match_a_reference_model_across_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        run(&mut db, "create index by_seq on bench (seq)").unwrap();
        let mut reference = std::collections::BTreeMap::<u32, i64>::new();
        let mut seed = 3u32;
        for step in 0..192 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let seq = (seed >> 8) % 49;
            match seed % 3 {
                0 if !reference.contains_key(&seq) => {
                    run(&mut db, &format!("bench.insert {{seq: {seq}, value: 1}}")).unwrap();
                    reference.insert(seq, 1);
                }
                1 => {
                    run(
                        &mut db,
                        &format!("bench.update {{seq == {seq}}} | set value = value + 1"),
                    )
                    .unwrap();
                    if let Some(value) = reference.get_mut(&seq) {
                        *value += 1;
                    }
                }
                _ => {
                    run(&mut db, &format!("bench.delete {{seq == {seq}}}")).unwrap();
                    reference.remove(&seq);
                }
            }
            if step % 24 == 0 {
                if step % 48 == 0 {
                    db.checkpoint().unwrap();
                }
                drop(db);
                db = PersistentDatabase::open(dir.path()).unwrap();
                let ExecutionResult::Documents(rows) =
                    run(&mut db, "bench.get {seq >= 0}").unwrap()
                else {
                    panic!("get")
                };
                let actual: std::collections::BTreeMap<_, _> = rows
                    .iter()
                    .map(|doc| {
                        let (Some(NovaValue::Int64(seq)), Some(NovaValue::Int64(value))) =
                            (doc.get("seq"), doc.get("value"))
                        else {
                            panic!("fields")
                        };
                        (u32::try_from(*seq).unwrap(), *value)
                    })
                    .collect();
                assert_eq!(rows.len(), actual.len());
                assert_eq!(actual, reference);
            }
        }
    }

    #[test]
    fn group_commit_isolates_invalid_or_expired_operations() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        let valid = parse("bench.insert {score: 42}").unwrap();
        let oversized = parse(&format!(
            "bench.insert {{content: \"{}\"}}",
            "x".repeat(5000)
        ))
        .unwrap();
        let now = Instant::now();
        let future = now + std::time::Duration::from_secs(5);
        let results =
            db.commit_insert_group(&[(&valid, now), (&oversized, future), (&valid, future)]);
        assert!(matches!(results[0], Err(NovaError::Timeout)));
        assert!(matches!(results[1], Err(NovaError::InvalidArgument(_))));
        assert!(matches!(results[2], Ok(ExecutionResult::Inserted(_))));
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .collection_counts(),
            [("bench".into(), 1)]
        );
    }

    #[test]
    fn successful_append_after_torn_tail_recovers_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        drop(db);
        OpenOptions::new()
            .append(true)
            .open(dir.path().join("database.wal"))
            .unwrap()
            .write_all(b"NVT1")
            .unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "bench.insert {score: 5}").unwrap();
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .collection_counts(),
            [("bench".into(), 1)]
        );
    }

    #[test]
    fn checkpoint_reclaims_the_wal_prefix_and_preserves_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        for sequence in 0..64 {
            run(&mut db, &format!("bench.insert {{seq: {sequence}}}")).unwrap();
        }
        let end = db.journal.end();
        let before = fs::read(dir.path().join("database.wal")).unwrap();
        assert!(db.retained_wal_bytes() > 0);
        db.checkpoint().unwrap();
        assert_eq!(db.retained_wal_bytes(), 0);
        assert_eq!(db.journal.end(), end);
        let after = fs::read(dir.path().join("database.wal")).unwrap();
        assert!(after.len() < before.len());
        assert_eq!(&after[..4], b"NVT2");
        // New commits after reclamation replay from the rotated base.
        run(&mut db, "bench.insert {seq: 64}").unwrap();
        assert!(db.retained_wal_bytes() > 0);
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .collection_counts(),
            [("bench".into(), 65)]
        );
    }

    #[test]
    fn crash_between_checkpoint_publication_and_reclamation_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        for sequence in 0..32 {
            run(&mut db, &format!("bench.insert {{seq: {sequence}}}")).unwrap();
        }
        // Publish a checkpoint at the current logical end but leave the old WAL
        // untouched, exactly as a crash before reclamation would.
        let pending = dir.path().join(PENDING);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)
            .unwrap();
        let offset = db.journal.end();
        db.write_checkpoint(&pending, offset).unwrap();
        run(&mut db, "bench.insert {seq: 99}").unwrap();
        drop(db);
        // An interrupted reclamation leaves a discarded temporary log.
        fs::write(dir.path().join("database.wal.reclaim"), b"partial").unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        assert!(!dir.path().join("database.wal.reclaim").exists());
        assert_eq!(db.collection_counts(), [("bench".into(), 33)]);
        db.checkpoint().unwrap();
        assert_eq!(db.retained_wal_bytes(), 0);
        drop(db);
        assert_eq!(
            PersistentDatabase::open(dir.path())
                .unwrap()
                .collection_counts(),
            [("bench".into(), 33)]
        );
    }

    #[test]
    fn missing_checkpoint_after_reclamation_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        run(&mut db, "bench.insert {score: 7}").unwrap();
        db.checkpoint().unwrap();
        let checkpoint = dir.path().join(CHECKPOINT);
        let stale = fs::read(&checkpoint).unwrap();
        run(&mut db, "bench.insert {score: 8}").unwrap();
        db.checkpoint().unwrap();
        drop(db);
        fs::write(&checkpoint, stale).unwrap();
        assert!(matches!(
            PersistentDatabase::open(dir.path()),
            Err(NovaError::Corruption(_))
        ));
        fs::remove_file(checkpoint).unwrap();
        assert!(matches!(
            PersistentDatabase::open(dir.path()),
            Err(NovaError::Corruption(_))
        ));
    }

    #[test]
    fn checkpoint_ahead_of_the_wal_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = PersistentDatabase::open(dir.path()).unwrap();
        run(&mut db, "create collection bench").unwrap();
        let pending = dir.path().join(PENDING);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)
            .unwrap();
        db.write_checkpoint(&pending, db.journal.end() + 1).unwrap();
        drop(db);
        assert!(matches!(
            PersistentDatabase::open(dir.path()),
            Err(NovaError::Corruption(_))
        ));
    }
}
