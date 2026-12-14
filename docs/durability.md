# NovaDB durability

Start the standalone server with `nova-server --listen 127.0.0.1:7400
--data-dir PATH`. Set `NOVADB_ADMIN_TOKEN` to a fresh 32-byte secret encoded as
64 hex digits before startup. Clients use the same secret through
`NOVADB_TOKEN`. Remote clients connect through an authenticated encrypted
tunnel to the loopback listener.

Studio and the standalone persistent server use `PersistentDatabase`. Each write
stages only affected records. A transaction frame contains length-checked NBF
operations and checksums. The engine flushes the completed frame before making
changes visible. `insert_batch` stages up to 10,000 inserts and commits them with
one flush. A failed validation discards the entire stage. An I/O error during
append or flush can make commit status unknown. The engine then requires a
reopen. Use durable request receipts to reconcile retries over TCP.

An exclusive directory lock protects the WAL and page checkpoint. The engine
loads a checkpoint or existing `database.pages`, then streams transactions
from the saved WAL offset. Recovery rejects a checkpoint outside the retained
WAL interval. It removes an incomplete tail and rejects complete frames with
invalid checksums. The index definitions and data share the same journal.
Recovery rebuilds the index entries once, then writes maintain only affected
keys.

When the server and Studio are closed, run
`nova-server --data-dir PATH --checkpoint`. The command packs records into
checksummed pages, flushes them, and publishes the checkpoint atomically.
It then atomically rotates the WAL to a new 16-byte header at the saved offset.
The new handle takes over before any further synchronization can fail. Reopen
the engine after a reclamation error. Startup removes temporary checkpoints and
WAL replacements abandoned by a previous process. Copy the whole database
directory for an offline backup, since a reclaimed WAL depends on its
checkpoint. Budget disk space for WAL growth between manual checkpoints.

Collections and indexes still reside in memory, including after checkpoint
recovery. The low-level `StorageEngine` and `IndexedBackend` remain separate
embedding APIs. A buffered `StorageEngine` insert requires synchronization,
and an `IndexedBackend<MemoryBackend>` keeps the underlying records in memory.
