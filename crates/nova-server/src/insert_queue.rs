use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use nova_core::error::{NovaError, Result};
use nova_executor::{ExecutionResult, PersistentDatabase};
use nova_query::Query;

const MAX_PENDING: usize = 256;
const MAX_GROUP: usize = 128;

struct Job {
    query: Query,
    deadline: Instant,
    reply: SyncSender<Result<ExecutionResult>>,
}

pub(crate) struct InsertQueue {
    sender: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
}

impl InsertQueue {
    pub(crate) fn new(db: Arc<RwLock<PersistentDatabase>>) -> Result<Self> {
        let (sender, queue) = mpsc::sync_channel(MAX_PENDING);
        let worker = thread::Builder::new()
            .name("novadb-commit".into())
            .spawn(move || committer(&db, &queue))?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
        })
    }

    pub(crate) fn submit(&self, query: Query, deadline: Instant) -> Result<ExecutionResult> {
        let (reply, response) = mpsc::sync_channel(1);
        let job = Job {
            query,
            deadline,
            reply,
        };
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| NovaError::InvalidState("insert queue closed".into()))?;
        sender.try_send(job).map_err(|error| match error {
            TrySendError::Full(_) => {
                NovaError::InvalidState("insert queue full before execution".into())
            }
            TrySendError::Disconnected(_) => {
                NovaError::InvalidState("insert queue closed before execution".into())
            }
        })?;
        response.recv().map_err(|_| {
            NovaError::InvalidState("commit outcome unknown after writer stopped".into())
        })?
    }
}

impl Drop for InsertQueue {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn committer(db: &RwLock<PersistentDatabase>, queue: &Receiver<Job>) {
    while let Ok(first) = queue.recv() {
        let mut batch = Vec::with_capacity(MAX_GROUP);
        batch.push(first);
        // Inserts queued during the previous disk flush can share this one.
        // Never wait to fill a batch once work is ready to commit.
        batch.extend(queue.try_iter().take(MAX_GROUP - 1));
        let queries = batch
            .iter()
            .map(|job| (&job.query, job.deadline))
            .collect::<Vec<_>>();
        let results = match db.write() {
            Ok(mut db) => db.commit_insert_group(&queries),
            Err(_) => (0..queries.len())
                .map(|_| Err(NovaError::Internal("database lock poisoned".into())))
                .collect(),
        };
        for (job, result) in batch.into_iter().zip(results) {
            let _ = job.reply.try_send(result);
        }
    }
}
