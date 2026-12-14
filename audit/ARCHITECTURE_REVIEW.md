# ARCHITECTURE_REVIEW.md - NovaDB (D: worktree)

> **Remediated build (2026-12-14):** the write path is now WAL + group commit with staged
> mutations, incremental in-memory indexes, durable receipts, checkpoint pages and crash-safe
> WAL reclamation. The server uses `mio` with blocking accepted streams and persistent sessions.
> Findings below describe the pre-remediation path; see **REMEDIATION_REPORT.md** for the
> current design and open items (TLS, rate limits, planner statistics, streaming reads).

**Audit date:** 2026-12-14
**Revision:** `ae2507a9ae1cac53df44880e4bef972d5b647f65` + uncommitted worktree changes (persistence/server)
**Focus:** the *shipped* path in this worktree, not the historical `nova serve` path from the 2026-12-13 audit.

---

## 1. What changed in this worktree

| Area | Change |
|---|---|
| New persistence layer | `crates/nova-executor/src/persistent.rs` (227 LOC): `PersistentDatabase`, snapshot read/write, exclusive lock |
| New server binary | `crates/nova-server/src/main.rs`: `nova-server --listen --data-dir`, requires `NOVADB_ADMIN_TOKEN` |
| Server plumbing | `NovaServer` generic over a pluggable `execute`/`catalog` function; `:collections` pseudo-command; auth mandatory |
| Auth | `AuthService::register_session` for operator-supplied bearer tokens |
| Trait | `ExecutionBackend::collection_counts` + `MemoryBackend: Clone` |
| Storage | `StorageEngine::ids()` iterator |
| Tests | integration test for snapshot reopen, index restore, failed-write rollback (151 → 137 tests overall in this checkout) |

The CLI (`nova`) is now a thin client only; the old `nova serve` command is gone.

---

## 2. Crate topology

```
nova-core      ids, values, documents, errors, logging
nova-nbf       binary document format
nova-wal       write-ahead log (NOT wired into the shipped path)
nova-buffer    page buffer pool (NOT wired into the shipped path)
nova-storage   page manager + StorageEngine (append pages, no fsync on insert)
nova-index     B+tree snapshots (full-file rewrite on change)
nova-query     lexer/parser/AST for NovaQL
nova-planner   plan selection (no cost model, no statistics)
nova-executor  MemoryBackend, IndexedBackend, evaluate, execute, PersistentDatabase
nova-intelligence  recommendation/evaluation helpers
nova-auth      Argon2id users, sessions, RBAC
nova-server    protocol, accept loop, NovaServer, nova-server binary
nova-client    per-query TCP client
nova-transaction   dead: not used by the server
```

**Dead weight:** `nova-wal`, `nova-buffer`, `nova-transaction` are not in the shipped path, yet they are declared as harness dependencies and the workspace still advertises durability/transaction ambitions. The persistence layer re-implements a snapshot file instead of using the WAL that already exists.

---

## 3. Shipped write path (critical)

```
client.execute(query)
  │  new TcpStream per statement                    nova-client:98
  ▼
server accept loop (non-blocking listener, 10 ms sleep)   nova-server:142,197
  │  thread per connection, global Mutex<PersistentDatabase>
  ▼
PersistentDatabase::execute                        persistent.rs:88
  ├─ clone ALL documents (MemoryBackend: Clone)     persistent.rs:93-95
  ├─ new TempDir + IndexedBackend::open             persistent.rs:22-32
  ├─ re-create every index                          persistent.rs:25-27
  ├─ execute the single statement                   persistent.rs:96
  ├─ write_snapshot:                                persistent.rs:161
  │    ├─ StorageEngine::open(temp file)
  │    ├─ insert header + every document (+ index records)
  │    ├─ pages.shutdown()  → sync_all()
  │    └─ rename temp → database.pages
  └─ swap self.working                               persistent.rs:98
```

Consequences (measured):

| N | single write | why |
|---:|---:|---|
| 100 | 19 ms | 100 page inserts + rename |
| 1,000 | 602 ms | 1,000 page inserts, O(pages) allocation |
| 10,000 | 40.9 s | 10,000 page inserts, quadratic allocation |

This is a **snapshot database**, not a transactional store. It is correct (atomic rename) and simple, and at ≤100 documents it is usable. Above that, write cost grows linearly per statement and quadratically for a bulk load.

### 3.1 Page allocation is itself O(pages)

`StorageEngine::insert` (`engine.rs:83`) scans/locates free space from the start of the page file on every insert. Measured per-100 batch cost: 8.4 ms at 100 pages → 85.9 ms at 1,600 pages. Combined with the snapshot rewrite this compounds: the 10,000-document snapshot takes 41 s, whereas writing 10,000 documents to SQLite takes 22 ms.

---

## 4. Read path

```
parse → authorize → lock global mutex → execute
  ├─ Get: scan(collection) → Vec<Document> (clone all) → filter → sort → limit
  ├─ IndexScan: scan_index → inner.scan() + filter   (full scan, B-09)
  └─ Update/Delete: full scan + mutate → triggers full snapshot rewrite
```

- Every `get` materializes the whole collection; at 1M docs that is 1.36 s and a large allocation.
- `bench.get {}` on 1M docs builds a response larger than 1 MiB and is truncated by `max_payload_bytes`; the work is not avoided.
- The planner has no statistics, so an index is used only for simple equality/range shapes and still degenerates to a scan.

---

## 5. Concurrency model

- `Arc<Mutex<B>>` for the whole database: one writer at a time, readers also serialize.
- Thread per TCP connection, one request per connection, no keep-alive, no pipelining.
- Accept loop polls every 10 ms instead of blocking.
- Result: 1-thread 98 QPS, 16-thread 905 QPS (reads), writes fully serialized; 7/160 requests failed at 16 threads.

---

## 6. Durability model

| Layer | Behaviour |
|---|---|
| `PersistentDatabase` | staging + `sync_all` + atomic rename → crash-atomic; no directory fsync on Windows; orphan `.tmp*` after crash |
| `StorageEngine` | no fsync on insert; `sync_all` only in `shutdown()`; survives process kill via OS cache, not power loss |
| `IndexedBackend` | index snapshots persisted independently of data; divergence on restart (B-07) |
| WAL | present in the workspace, unused |

---

## 7. Technical debt inventory

| Debt | Impact | Location |
|---|---|---|
| Snapshot-per-statement | O(n) writes, O(n²) loads | `persistent.rs` |
| Duplicate persistence stacks (StorageEngine vs PersistentDatabase vs IndexedBackend) | three inconsistent durability stories | `nova-storage`, `nova-executor` |
| Unused WAL/buffer/transaction crates | false capability signals | workspace |
| Index rewrites whole tree on change | 128 inserts/s | `nova-index` |
| Index scan falls back to collection scan | indexes are cosmetic at scale | `indexed.rs` |
| Full-collection materialization per query | memory + latency | `backend.rs`, `executor.rs` |
| 10 ms polling accept loop | latency floor | `nova-server` |
| One connection per query | port exhaustion, 23.7% failures | `nova-client` |
| No commit protocol / request IDs | ambiguous outcomes | `nova-server`, `persistent.rs` |
| `assert_is_empty` lint failures | red CI | `nova-index`, `nova-intelligence` tests |
| No MSRV declaration | toolchain drift | workspace `Cargo.toml` |

---

## 8. What is well designed

- `nova-core` types are clean and explicit (no implicit numeric coercion).
- Parser, planner and executor are separated and easy to test.
- Auth primitives are solid (Argon2id, dummy hash, redaction, RBAC).
- Snapshot format is versioned, checksummed, and validated on read.
- The database lock and single-writer model are explicit and enforced.
- The audit surface (`:collections`) and generic `execute`/`catalog` hooks are pragmatic.

---

## 9. Recommended target architecture

1. **WAL + page store.** Append a commit record, fsync (group commit), update pages in place. Reuse `nova-wal` rather than a parallel snapshot format.
2. **One backend abstraction.** `PersistentDatabase` should wrap `StorageEngine` (not `MemoryBackend`), with `IndexedBackend` layered on top.
3. **Async server.** `tokio`, `accept()` without polling, request IDs, pipelining, `RwLock`/sharded state, per-query deadlines.
4. **Block-based indexes** with incremental insert/delete, plus statistics for the planner.
5. **Streaming execution.** Iterators instead of `Vec<Document>`, with a response-size-aware limit pushdown.
6. **Crash recovery.** WAL replay, temp-file sweep, index rebuild-on-mismatch.

---

## 10. Architecture score: 5.5 / 10

Clean crate boundaries and good primitives, undermined by a snapshot-per-statement persistence hack that makes the product unusable at scale and duplicates three inconsistent storage mechanisms.
