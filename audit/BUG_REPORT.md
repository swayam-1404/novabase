# BUG_REPORT.md - Defect Register (re-run on `D:\workspace\novabase`)

> **Remediated build (2026-12-14):** several defects in this register are fixed in the current
> worktree (B-01/B-02/B-03/B-04/B-07/B-09/B-10/B-12 and WAL retention). Consult
> **REMEDIATION_REPORT.md** §5 for the resolved list and `results/remediation/` for current
> evidence before acting on an entry below.

**Audit date:** 2026-12-14
**Revision:** `D:\workspace\novabase` @ `ae2507a9ae1cac53df44880e4bef972d5b647f65` (dirty worktree: uncommitted `PersistentDatabase`, `nova-server` changes)
**Legend:** P0 = data loss / unusable / wrong results · P1 = serious defect with workaround · P2 = quality · P3 = polish
**Status:** `reproduced` = observed in this audit · `blocked` = could not be exercised · `passed` = checked and working

---

## Summary

| ID | Sev | Component | Status | One-line |
|---|---|---|---|---|
| B-01 | P0 | `nova-executor/persistent.rs` | reproduced | Every statement rewrites the entire database; 40.9 s per write at 10K |
| B-02 | P0 | `nova-server` / `nova-client` | reproduced | 23.7% of inserts fail; per-query TCP connections + non-blocking accepted sockets on Windows |
| B-03 | P0 | `nova-server` | reproduced | 10 ms poll interval sets a 10.6 ms floor on every query |
| B-04 | P0 | `nova-server` / `persistent.rs` | reproduced | 182 error-returning writes were committed; commit status is ambiguous |
| B-05 | P0 | `nova-executor/evaluate.rs` | reproduced | `contains` on a missing field errors instead of returning false |
| B-06 | P0 | `nova-query` / `nova-executor` | reproduced | `_id == "hex"` matches nothing; documented behavior fails |
| B-07 | P1 | `nova-executor/indexed.rs` | reproduced | Indexes persist, data does not; index cannot be recreated |
| B-08 | P1 | `nova-storage/engine.rs` | reproduced | No fsync on insert; durability depends on OS cache |
| B-09 | P1 | `nova-executor/indexed.rs` | reproduced | Index scan examines every document (2,000 for 20 matches) |
| B-10 | P1 | `nova-executor/executor.rs` | reproduced | Failed update/delete leaves partial changes applied |
| B-11 | P1 | `nova-server` | reproduced | One global mutex + thread-per-connection; no pipelining |
| B-12 | P1 | `persistent.rs` | reproduced | Crash leaves orphan temporary snapshots (32 KB) forever |
| B-13 | P1 | `nova-server` | reproduced | Plaintext bearer tokens, no TLS, no query deadline, no rate limit |
| B-14 | P2 | CI | reproduced | `cargo clippy -D warnings` fails (6 errors) |
| B-15 | P2 | `nova-index` | reproduced | Torn index snapshot is an unrecoverable hard error |
| B-16 | P3 | manifests | reproduced | Unused dependencies + workspace `authors` warnings |
| B-17 | P2 | `nova-planner` / `nova-executor` | reproduced | Without an index, reads are full scans (0.44–0.71 s at 1M); range filters never use an index |
| B-18 | P1 | `nova-executor/durable_state.rs` | reproduced | Update/delete fail above 65,536 docs unless the filter field is indexed |

---

## P0 — Critical

### B-01 — Full-database rewrite on every write (O(n) per statement, O(n²) to load)

**Component:** `crates/nova-executor/src/persistent.rs:88-100` (`execute`), `:22-32` (`WorkingDatabase::new`), `:161-202` (`write_snapshot`)
**Status:** reproduced

**Reproduction**
```powershell
& persist_probe.exe snapshot audit\tmp\persist\p1000\database.pages 1000
& persist_probe.exe open     audit\tmp\persist\p1000
& persist_probe.exe snapshot audit\tmp\persist\p10000\database.pages 10000
& persist_probe.exe open     audit\tmp\persist\p10000
```

**Expected:** a single insert costs O(1) or O(log n) independent of dataset size.
**Actual:**

| N | single insert |
|---:|---:|
| 100 | 19.0 ms |
| 1,000 | 601.9 ms |
| 10,000 | 40,908.6 ms |

`execute` clones `current.inner()` (all documents), builds a brand-new `IndexedBackend` in a fresh `TempDir`, re-creates every index, then serializes every document into a new page file and renames it. Loading 1K docs through the server measured **5.9 docs/s** and 170 s; loading 10K is quadratic and was not feasible.

**Evidence:** `audit/results/competitive/novadb-server-1000.jsonl`, `audit/results/durability-persistent.json`
**Remediation:** replace snapshot-per-statement with a WAL + in-place page updates (or an LSM). Commit must append a small record, not rewrite the world. Until then, document a hard dataset limit (~1K).

---

### B-02 — Connection failures under load (per-query TCP + non-blocking accepted sockets)

**Component:** `crates/nova-client/src/lib.rs:98` (new `TcpStream` per `execute`), `crates/nova-server/src/lib.rs:142` (listener set non-blocking), `:176-201` (accept loop) — accepted streams are never switched back to blocking.
**Status:** reproduced

**Reproduction**
```powershell
& accept_mode.exe          # client idles 100 ms → read err os error 10035 (WouldBlock)
& bench_server.exe 127.0.0.1:57620 1000 16
```

**Expected:** 1,000 inserts succeed; idle connections are readable.
**Actual:** 237/1,000 inserts failed (23.7%), samples `os error 10060` (connect/read timeout) and `os error 10035`; p99 point read 5,008 ms. `accept_mode.exe` proves an accepted socket inherits non-blocking mode on Windows.

**Evidence:** `novadb-server-1000.jsonl` (`load_failures:237`, `load_error_samples`), `accept_mode` output.
**Remediation:** call `stream.set_nonblocking(false)` immediately after `accept` (or use a blocking listener + thread pool / tokio). Add a client connection pool with request IDs; stop opening one socket per statement.

---

### B-03 — 10 ms polling floor on every query

**Component:** `crates/nova-server/src/lib.rs:39` (`poll_interval: 10 ms`), `:197-198` (`thread::sleep`)
**Status:** reproduced

**Expected:** point read ≈ engine latency (0.3 ms in-process).
**Actual:** p50 **10.6 ms**, p95 11.9 ms, even for an equality lookup on an indexed field. The accept loop sleeps 10 ms between polls, so every connection waits on average 5 ms and worst case 10 ms before being accepted.

**Evidence:** 1K benchmark p50/p95; in-process `read_ms` in `persist_probe open` = 0.3 ms.
**Remediation:** blocking `accept()` (no polling), or epoll/IOCP via tokio. `poll_interval` should not exist in a production server.

---

### B-04 — Ambiguous commit status: errors are persisted

**Component:** `nova-server` protocol; `persistent.rs` commit path
**Status:** reproduced

**Reproduction:** load 1,000 docs with 16 threads, kill `nova-server`, restart, `:collections`.
**Expected:** documents on disk = acknowledged successes (763).
**Actual:** **945** documents on disk. At least **182 statements that returned an error to the client were committed**. There is no request ID, idempotency key, or transaction boundary the client can use to resolve the ambiguity.

**Evidence:** `durability-persistent.json`; `:collections` after restart = `bench 945`.
**Remediation:** add request IDs + idempotent write tokens, or a transaction/commit protocol. Never report failure after the commit point; if the response is lost, the client must be able to query the outcome.

---

### B-05 — `contains` on a missing field is an error, not `false`

**Component:** `crates/nova-executor/src/evaluate.rs`
**Status:** reproduced

**Reproduction**
```
c.get { tags contains "rust" }     // c has documents without a `tags` field
```
**Expected:** `ids=[1, 3, 5]` (missing field behaves as an empty array).
**Actual:** `invalid argument: query execution: left operand of contains must be an array, got missing`.

**Evidence:** `audit/results/semantics.jsonl` case `contains-missing-field`.
**Remediation:** treat `RuntimeValue::Missing` (and `Null`) as an empty array for `contains`/`in`.

---

### B-06 — `_id` cannot be queried with a string

**Component:** `crates/nova-query` (no `NovaId` literal), `crates/nova-executor/src/evaluate.rs` (no string→NovaId coercion)
**Status:** reproduced

**Reproduction**
```
c.get { _id == "00000000000000010000000000000001" }
c.get { _id == "nova_00000000000000010000000000000001" }
```
**Expected:** the matching document (as documented by the audit semantics suite).
**Actual:** `Documents([])` in both cases. Documents can only be addressed by predicate scans, so point update/delete by ID is impossible.

**Evidence:** `semantics.jsonl` cases `id-string-query-documented-behavior`, `id-string-prefixed-query-documented-behavior`.
**Remediation:** add a `NovaId` literal and coerce string literals when the left side is `_id`; or expose `get_by_id`.

---

## P1 — Serious

### B-07 — IndexedBackend loses all data on restart but keeps the index

**Component:** `crates/nova-executor/src/indexed.rs`, `crates/nova-index`
**Status:** reproduced

**Reproduction**
```powershell
& storage_crash.exe index-write audit\tmp\scidx 200
& storage_crash.exe index-reopen audit\tmp\scidx     # {"indexes":1,"data_documents":0}
& storage_crash.exe index-recreate audit\tmp\scidx   # error: already exists
```
**Expected:** index and documents consistent after restart.
**Actual:** index metadata survives, documents do not; the stale index blocks re-creation. `PersistentDatabase` sidesteps this by rebuilding indexes in a fresh temp directory on every open/write (which is also the source of B-01's cost).

**Remediation:** persist documents with the index, rebuild indexes on open when data changes, or delete stale index files when the data file is absent.

---

### B-08 — StorageEngine never fsyncs on insert

**Component:** `crates/nova-storage/src/engine.rs:83-125`, `:167-169`
**Status:** reproduced

`insert()` writes pages but never calls `sync_all()`. Only `shutdown()` syncs. A process kill recovers 400/400 documents because the OS page cache flushes them, but **power loss can lose all un-synced writes**. No WAL is wired into this path.

**Remediation:** WAL + `sync_data` on commit (`fdatasync` equivalent); group commit for throughput.

---

### B-09 — Index scan examines every document

**Component:** `crates/nova-executor/src/indexed.rs` (`scan_index`), `crates/nova-planner`
**Status:** reproduced

`atomicity.exe` case `index-scan-examines-all-documents`: 2,000 documents examined to return 20 matches. The index is consulted, then the executor falls back to `inner.scan()` and filters. Indexing buys no asymptotic speedup.

**Evidence:** `audit/results/atomicity.jsonl`.
**Remediation:** yield documents directly from index leaf entries (or use covering indexes) instead of re-scanning the collection.

---

### B-10 — Failed update/delete leaves partial changes applied

**Component:** `crates/nova-executor/src/executor.rs`
**Status:** reproduced

`update-partial-failure`: an injected failure after the first document leaves exactly 1 of 3 documents updated and returns an error. `delete-partial-failure`: 1 of 3 deleted. There is no statement-level atomicity.

**Evidence:** `audit/results/atomicity.jsonl`.
**Remediation:** apply to a staged copy and swap, or implement per-statement rollback/undo.

---

### B-11 — Global mutex, thread-per-connection, no pipelining

**Component:** `crates/nova-server/src/lib.rs:145` (`Arc<Mutex<B>>`), `:183` (`thread::spawn` per connection)
**Status:** reproduced

All reads and writes serialize on one mutex; each TCP connection gets an OS thread; one request per connection. 16-thread read QPS is 905 (SQLite 43,666 at 8 threads), and 7/160 concurrency requests failed at 16 threads.

**Remediation:** `tokio` accept loop, `Arc<RwLock<B>>` or sharded state, connection reuse with pipelined request IDs.

---

### B-12 — Aborted snapshot temp files are never cleaned up

**Component:** `crates/nova-executor/src/persistent.rs:162-194`
**Status:** reproduced

Kill during a commit leaves `.tmpXXXXXX` (32,768 bytes) in the data directory permanently. `PersistentDatabase::open` does not sweep stale temp files.

**Evidence:** `audit\tmp\persist\crash` contains `.tmpZn0Go0` 32,768 bytes after the kill test.
**Remediation:** on open, delete `.tmp*` files older than the lock acquisition, or use a fixed journal file with truncate-on-open.

---

### B-13 — Transport/security hardening gaps

**Component:** `nova-server`, `nova-auth`
**Status:** reproduced (design-level)

- Bearer token is sent in plaintext; no TLS.
- No per-query deadline or result-size limit beyond `max_payload_bytes = 1 MiB`.
- No rate limiting, lockout, or connection accounting beyond `max_connections = 64`.
- Auth is now **mandatory** (good) and the database directory is exclusively locked (good).
- Token comparison uses a `HashMap` lookup (not constant-time); tokens are 256-bit hex, so practical risk is low.

**Remediation:** TLS (`rustls`), tokens hashed at rest, constant-time compare, query deadlines, rate limits, per-connection budgets.

---

## P2 — Quality

### B-14 — Clippy gate fails
`cargo clippy --workspace --all-targets -- -D warnings` → 6 × `clippy::assert_is_empty` in `nova-index` and `nova-intelligence` test code. Not a runtime bug, but CI cannot be green. Fix the assertions (`assert!(x.is_empty())`).

### B-15 — Torn index snapshot is unrecoverable
`atomicity.exe` case `index-torn-snapshot-no-recovery` → `Corruption("index checksum mismatch")` on reopen; no fallback, no rebuild. A checksum should trigger "discard and rebuild", not a dead database.

---

## P3 - Polish

### B-16 - Manifest warnings
`workspace.package.authors` unused; harness declares unused `nova-buffer` and `nova-transaction`. Declare an MSRV (`rust-version`) and test against it; the clippy failure is toolchain drift.

---

## Findings added by the 2026-12-14 remediation benchmark

### B-17 - Unindexed reads are full scans; range predicates never use an index (P2)

**Component:** `crates/nova-executor/src/durable_state.rs` (`Staged::visit`), `crates/nova-planner`
**Status:** selective range access fixed. Predicates on fields with no
secondary index still scan. The builtin `_id` lookup uses the primary map.
See [planner and workload results](B1718_REPORT.md).

With no index on the filter field every predicate is a collection scan. Measured p50 at
1,000,000 documents: point (`name`) **709.5 ms**, equality (`score`) **573.6 ms**, range
(`age`) **446.3 ms**, `active` scan **467.7 ms**.

In the baseline, adding indexes to `name`, `score` and `age` took 1.976 s,
point reads reached 0.076 ms p50, and the range still took 411.373 ms p50.
The follow-up estimates equality buckets and bounded ordered intervals and
chooses scans when fetching candidates indirectly would cost more.

### B-18 - Update/delete fail above 65,536 documents without a matching index (P1)

**Component:** `crates/nova-executor/src/durable_state.rs:322-330` (`check_size`),
`:358-363` (`materialized_limit`); server statement deadline
**Status:** fixed for selective or limited mutations. The materialization limit
still applies to documents retained for a statement. The deadline bounds scan
work independently. See [regressions and 1M results](B1718_REPORT.md).

When a deadline is set, `materialized_limit()` returns **65,536**. Mutations collect their
candidates with `Staged::scan`, which calls `check_size(rows.len())` **before** any predicate
runs. An unindexed `update`/`delete` therefore fails as soon as the collection exceeds 65,536
documents — even when the filter matches exactly one — with
`invalid argument: query exceeds document budget; narrow the filter`. Reads are unaffected
because they stream through `visit` and stop early.

| Dataset | Update | Delete |
|---:|---|---|
| 100,000 | **50/50 errors** | **50/50 errors** |
| 1,000,000 | **5/5 errors** | **5/5 errors** |

**Workaround (verified at 1M):** create an index on the filter field. After
`create index bench_name on bench (name)`, update and delete both return `Updated(1)` /
`Deleted(1)`; the first calls took 18 ms / 15 ms and the steady-state benchmark p50 is
**1.2 ms** for both.

**Resolution:** filter incrementally before retaining mutation targets.
Evaluation or timeout errors discard the staged statement.

### B-19 - Reclaimed WAL could hide a missing checkpoint (P0)

**Status:** fixed in the persistent engine. Startup rejects an offset before
the retained WAL base. Reclamation also takes ownership of the published
replacement handle before directory synchronization. An error then requires
the database to reopen before accepting more writes.

---

## Passed / positive findings

| Check | Result |
|---|---|
| `cargo fmt --all -- --check` | pass |
| `cargo build --workspace --release` | pass |
| `cargo test --workspace` | 137/137 pass |
| Crash-atomic snapshot commit | pass (200→240, no torn file) |
| Exclusive database lock | pass (second open -> `os error 33`) |
| Executor filter correctness at 100K/1M | pass (1,000/1,000, 10,000/10,000) |
| Mandatory bearer auth | pass (unauthenticated `:collections` rejected) |
| Collection catalog endpoint | pass (`:collections` returns counts) |
| `StorageEngine` process-kill recovery | pass (400/400, OS cache) |
| SQLite / MongoDB / DuckDB crash recovery | pass (20,000 rows) |

---

*Every reproduction command in this report is listed in `REPRODUCTION_GUIDE.md`. Raw evidence is in `audit/results/`.*
