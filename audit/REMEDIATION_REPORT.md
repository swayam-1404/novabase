# Remediation Report — NovaDB (D: worktree)

**Date:** 2026-12-14
**Base revision:** `ae2507a9ae1cac53df44880e4bef972d5b647f65` (dirty worktree, uncommitted remediation)
**Host:** Windows 11, Rust 1.100.1, GNU toolchain (`stable-x86_64-pc-windows-gnu`)
**Purpose:** record what changed after the first audit, with reproducible evidence under `audit/results/remediation/`.

The [B-17/B-18 follow-up](B1718_REPORT.md) covers the subsequent planner,
execution budget, and WAL changes. The measurements here are its baseline.

This report supersedes the performance and durability findings of the first audit set
(`AUDIT_REPORT.md`, `BENCHMARK_REPORT.md`, `BUG_REPORT.md`, `SECURITY_REPORT.md`,
`ARCHITECTURE_REVIEW.md`, `TEST_COVERAGE.md`) wherever they conflict. Those reports are
kept for history and now carry a banner pointing here.

---

## 1. Implementation changes

### 1.1 WAL-backed commits and crash-safe reclamation

The shipped path is `PersistentDatabase` (`crates/nova-executor/src/persistent.rs`) over an
append-only transaction log (`journal.rs`). Each statement or group commit appends one frame,
`sync_data`s it, and only then publishes the result. Recovery replays committed records.

Reclamation adds a versioned **WAL file header** (`NVT2`) carrying the logical base offset of
the first frame:

- `Journal::open` reads the header; pre-header (`NVT1`) logs remain readable with base `0`.
- `PersistentDatabase::checkpoint` writes and `sync`s the new checkpoint pages, atomically
  renames them over `database.checkpoint.pages`, **then** calls `Journal::reclaim(offset)`.
- `reclaim` writes a fresh header-only log with base `offset` to a temporary file, `sync`s it,
  atomically renames it over `database.wal`, and reopens the live handle.
- The follow-up rejects a checkpoint before the retained WAL base or past the WAL end.
- An interrupted reclamation leaves only `database.wal.reclaim`, which `Journal::open` deletes
  before reading the live log.

Crash windows:

| Crash point | Recovery |
|---|---|
| Before checkpoint rename | old checkpoint + old WAL replay from old offset |
| After checkpoint rename, before reclaim | old WAL retained; replay starts at new checkpoint offset |
| During reclaim temp write | temp discarded; old WAL intact |
| After reclaim rename | log starts at the checkpoint offset; replay is a no-op |

Measured on the 1M document set (`results/remediation/large-restart-checkpoint.json`): replaying
the 147.5 MB log without a checkpoint starts in **3.73 s** with exact counts and rebuilt indexes;
`--checkpoint` takes **6.59 s**, writes 151.7 MB of pages, shrinks the WAL to its **16-byte
header**, leaves no temp files, and the next start takes **4.36 s** with identical results.

Tests: `checkpoint_reclaims_the_wal_prefix_and_preserves_recovery`,
`crash_between_checkpoint_publication_and_reclamation_recovers`,
`checkpoint_ahead_of_the_wal_is_rejected`, `replay_discards_truncated_tail_and_rejects_complete_corruption`,
plus the existing process-kill scenarios.

### 1.2 Atomic index snapshots and data/index rollback

- `BPlusTree::sync` now writes a sibling `.tmp` snapshot, `sync_all`s it, and renames it over
  the live file. A failed sync leaves the previous valid snapshot intact instead of a
  truncate-then-write hole.
- `IndexCatalog::insert_document` / `replace_document` / `delete_document` record an undo list
  for every in-memory tree mutation. On any error they revert the trees and re-synchronize the
  collection, so a partially failed multi-index write cannot keep some indexes ahead.
- `IndexedBackend` rolls the wrapped data mutation back when index publication fails:
  insert → delete, replace → replace(old), delete → insert(old). A rollback failure is reported
  as `InvalidState` telling the caller to reopen.
- `IndexedBackend::drop_collection` now removes derived index files first, so a later data
  failure cannot leave indexes pointing at a dropped collection.

Tests / evidence: `failed_index_publication_rolls_back_the_data_mutation`,
`failed_sync_keeps_the_previous_valid_snapshot`, and
`results/remediation/atomicity.jsonl` (6/6 cases pass, including rollback and leftover-temp).

### 1.3 Explicit durable page API

`PageManager` documents that `append`/`write` only reach the OS cache, and adds
`append_durable`/`write_durable`, which write and `sync_all` before returning. Checkpoint
writing still batches pages into a temporary file and syncs once, then renames.

Test: `durable_append_and_write_need_no_explicit_sync`.

---

## 2. Gates

| Gate | Result |
|---|---|
| `cargo fmt --all -- --check` | pass |
| `cargo build --workspace --release` | pass |
| `cargo test --workspace` | pass (153 tests) |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `x86_64-unknown-linux-gnu` cross-check (compile only) | pass (`cargo check --workspace --target x86_64-unknown-linux-gnu`, 24.5 s) |
| Engine RustSec audit | 0 vulnerabilities (unmaintained/unsound informational warnings only) |
| Studio `npm audit` | 0 vulnerabilities |

The Linux cross-check is **not** runtime verification; see §6.

---

## 3. Performance evidence

### 3.1 In-process persistent engine (`results/remediation/phase1-storage.csv`)

| Documents | Legacy single insert | WAL single insert | Batched docs/s | Batch | Checkpoint s | Reopen s | Indexed point p50 |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 34.1 ms | 2.9 ms | - | - | - | - | - |
| 1,000 | 579.8 ms | 2.1 ms | - | - | - | - | - |
| 10,000 | 41,535.1 ms | 3.9 ms | 72,828 | 256 | 0.041 | 0.069 | 0.0017 ms |
| 100,000 | - | - | 67,398 | 256 | 0.504 | 0.565 | 0.0018 ms |
| 1,000,000 | - | - | 68,496 | 256 | 3.451 | 3.611 | 0.0011 ms |

Single-statement cost is now dominated by one durable WAL sync, not a whole-database rewrite.

### 3.2 TCP server (`results/remediation/novadb-server-*.jsonl`)

All runs: shipped `nova-server`, 16 load threads, one persistent TCP connection per client,
zero load failures, and `score == 42` returns the exact expected count (10 at 1K … 10,000 at 1M).

**As-shipped (no index created).** Every predicate is a collection scan.

| Documents | Load docs/s | Point p50 | Equality p50 | Range p50 | Scan p50 | Update p50 | Delete p50 | Point QPS 1/4 threads |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 5,463 | 0.53 ms | 0.49 ms | 0.53 ms | 0.40 ms | 3.2 ms | 3.2 ms | 1,434 / 4,237 |
| 10,000 | 5,941 | 6.6 ms | 5.2 ms | 6.2 ms | 4.9 ms | 19.3 ms | 18.0 ms | 142 / 599 |
| 100,000 | 5,693 | 141.4 ms | 100.5 ms | 105.2 ms | 68.1 ms | **0.1 ms, 50/50 errors** | **0.1 ms, 50/50 errors** | 9 / 34 |
| 1,000,000 | 5,153 | 709.5 ms | 573.6 ms | 446.3 ms | 467.7 ms | **0.1 ms, 5/5 errors** | **0.0 ms, 5/5 errors** | 2 / 8 |

The update/delete medians are meaningless because every call fails immediately with
`invalid argument: query exceeds document budget; narrow the filter` (B-18). The executor
collects mutation candidates with `Staged::scan`, which checks the **whole collection size**
against the deadline budget (65,536) before any predicate runs, so an unindexed `update` or
`delete` on a larger collection fails even when the filter matches one document. This is a real
product limitation, not a benchmark artifact; it is reproducible from the CLI with any unindexed
field. Reads do not hit it because they stream through `visit` with early stop and only check
the deadline.

**Index-backed 1,000,000.** Same load, then
`create index bench_name on bench (name)`, `bench_score`, `bench_age` (total build **1.98 s**):

| Metric | Unindexed | Indexed |
|---|---:|---:|
| Load rate | 5,153 docs/s | 4,650 docs/s |
| Point read p50 | 709.5 ms | **0.076 ms** |
| Equality (`score == 42`) p50 | 573.6 ms | **19.7 ms** |
| Range (`age`) p50 | 446.3 ms | 411.4 ms (still a scan) |
| `active` scan p50 | 467.7 ms | 323.7 ms |
| Update p50 (errors) | 0.1 ms (5/5) | **1.2 ms (0/5)** |
| Delete p50 (errors) | 0.0 ms (5/5) | **1.2 ms (0/5)** |
| Point QPS, 1 / 4 threads | 2 / 8 | **1,563 / 6,726** |
| `score == 42` count | 0.420 s | 0.036 s |

The second load is ~10% slower than the first. Both runs create no index until after the load,
so this is run-to-run variance on the same machine/disk, not index maintenance. The WAL grew to
**147.5 MB** for 1M inserts (~147 B/doc); a checkpoint publishes pages and reclaims it.

Range predicates remain scans because the planner only selects exact-equality index scans
(B-17). Equality and point lookups are fully index-backed, and so are updates/deletes once a
matching index exists.

### 3.3 Memory

| Measurement | Value | Evidence |
|---|---:|---|
| In-process 1M load, peak RSS | 716 MiB | `results/remediation/novadb-server-1000000-memory.json` |
| TCP server 1M load, peak working set | **1,392.8 MiB** | `results/remediation/novadb-server-1000000-indexed-memory.json` |
| TCP server 1M load, peak private bytes | 1,423.6 MiB | same (113 samples, 2 s interval) |

Server memory is roughly 1.4 GiB for 1M documents in this build (indexes, WAL buffers and the
insert queue included); the in-process sample excludes the server runtime and queue. This is a
memory-efficiency gap, not a correctness issue, and it is recorded rather than optimized here.

---

## 4. Durability, crash and correctness evidence

| Probe | Evidence | Result |
|---|---|---|
| 1M TCP load | `results/remediation/novadb-server-1000000.jsonl` | 1,000,000/1,000,000 inserts, 0 failures; `score==42` exactly 10,000/10,000 |
| 1M TCP load with indexes | `results/remediation/novadb-server-1000000-indexed.jsonl` | 1,000,000 inserts, 0 failures; index build 1.98 s; update/delete 0 errors |
| 1M restart from WAL (no checkpoint) | `results/remediation/large-restart-checkpoint.json` | 3.73 s startup; 999,995 docs (5 benchmark deletes), `score==42` 10,000/10,000, point read OK; indexes rebuilt |
| 1M checkpoint and reclaim | same | WAL **147,543,189 → 16 bytes**; 151.7 MB checkpoint; no temp leftovers; restart 4.36 s with identical counts |
| Forced process kills (5 trials) | `results/remediation/process-kill.json` | every reported commit recovered; 1 extra in-flight commit recovered in each trial (durable before acknowledgement); 0 leftover temp files |
| 16-writer concurrency | user-reported run | 160/160 increments recovered |
| Semantics suite | `results/remediation/semantics.jsonl` | 43/43 pass |
| Statement atomicity | `results/remediation/atomicity.jsonl` | 6/6 pass |
| WAL reclaim crash windows | `cargo test -p nova-executor` | pass |
| Actual power loss | — | **blocked**, see §6 |
| PostgreSQL durable restart | — | **blocked** (not re-run) |
| Redis AOF durability | — | **unverified** (earlier probe had AOF disabled) |

The "1 extra commit" in each kill trial is expected: the server writes the response after the
durable commit, so a kill can land between the two. It is a *recovered* commit, not a lost one.

---

## 5. Resolved audit findings

| ID | Finding | Status |
|---|---|---|
| B-01 | full-database rewrite per statement | resolved: WAL + group commit |
| B-02 | non-blocking accepted streams / insert failures | resolved: blocking streams, event-driven accept |
| B-03 | 10 ms polling accept loop | resolved: `mio` event loop |
| B-04 | error after commit / ambiguous outcome | resolved: synchronous WAL commit before response; durable receipts for retries |
| B-07 | index/data divergence on sync failure | resolved: atomic snapshots + rollback (§1.2) |
| B-12 | orphan temp snapshot files | resolved for WAL/checkpoint/index; legacy `.tmp` sweep covered by atomic rename |
| B-09 | index scan falls back to full scan | resolved for backends with an efficient `get_many`; the default trait fallback is still a scan |
| B-10 | partial update/delete | resolved: staged mutations + executor rollback |
| — | WAL retained forever | resolved: crash-safe reclamation (§1.1) |
| — | page API durability ambiguity | resolved: `*_durable` variants (§1.3) |

---

## 6. Open and blocked items

| Item | State | Reason |
|---|---|---|
| B-17 unindexed scans / range index selection | open | equality indexes work (point p50 0.076 ms at 1M); range predicates always scan (~0.44 s at 1M), and unindexed reads are 0.44–0.71 s |
| B-18 mutating scans above 65,536 documents | open | the mutation candidate scan rejects a collection larger than 65,536 before filtering, so unindexed `update`/`delete` fail even for one match; creating an index fixes it (verified at 1M), and the error should name that remedy |
| Server memory at 1M | open | ~1.4 GiB working set for 1M docs under TCP load; correctness unaffected, efficiency not addressed |
| Linux **runtime** verification | **blocked** | host has no WSL distro, Docker, or Linux VM; cross-compilation only proves the code builds |
| Actual power-loss durability | **blocked** | no controllable power-loss rig; process kills cannot prove `fsync`/device-cache behaviour |
| Automatic checkpoint scheduling | open | reclamation is crash-safe, but a checkpoint still runs explicitly (`--checkpoint`) or on operator action; the WAL grows between checkpoints |
| Native TLS | open | remote access is loopback plus an operator-provided encrypted tunnel |
| Per-token rate limits / quotas | open | not implemented |
| PostgreSQL durable-outage restart | blocked | not re-run in this pass |
| Redis AOF durability | unverified | prior probe ran with AOF disabled |
| Studio transitive `glib` advisory | open | informational `RUSTSEC-2024-0429` (`glib 0.18.5`) in the Linux dependency tree; no known-fixed Tauri line adopted yet |
| Fuzzing (parser, protocol, snapshot) | not run | same as first audit |
| Long endurance soak | not run | same as first audit |

---

## 7. Reproduce

```powershell
. .\audit\scripts\env.ps1
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# focused remediation tests
cargo test -p nova-executor checkpoint
cargo test -p nova-executor failed_index
cargo test -p nova-index failed_sync
cargo test -p nova-storage durable_

# atomicity / semantics evidence
cargo run -q --manifest-path audit\harness\Cargo.toml --bin atomicity

# TCP server benchmark (as-shipped, unindexed: every predicate is a scan)
$env:NOVADB_ADMIN_TOKEN='<64 hex digits>'
target-gnu-audit\release\nova-server.exe --listen 127.0.0.1:7411 --data-dir <empty-dir>
$env:NOVADB_TOKEN=$env:NOVADB_ADMIN_TOKEN
target-gnu-audit\release\bench_server.exe 127.0.0.1:7411 1000000 16

# Same run, then create indexes before measuring (the fair configuration)
target-gnu-audit\release\bench_server.exe 127.0.0.1:7411 1000000 16 name,score,age

# Restart / checkpoint / reclaim on the 1M directory (stop the server first)
target-gnu-audit\release\nova-server.exe --data-dir <dir>
target-gnu-audit\release\nova-server.exe --checkpoint --data-dir <dir>
```
