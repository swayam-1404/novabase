# FIX_ROADMAP.md — Remediation Plan (D: worktree)

**Principle:** stop making the write path worse. The persistence model is the product's central defect; no performance work above the storage layer matters until it is replaced.

> **Status update 2026-12-14 (remediation pass):** Phase 0 and the critical parts of Phases 1–3
> are implemented in the dirty worktree. WAL commits, group commit, durable receipts, atomic
> index snapshots, index/data rollback, crash-safe WAL reclamation, event-driven accept, and
> statement-level atomicity are in place and tested. See `REMEDIATION_REPORT.md` for evidence.
> The [planner and durability follow-up](B1718_REPORT.md) contains the latest measurements.

| Original item | Status 2026-12-14 |
|---|---|
| Phase 0 gates (fmt/build/test/clippy/audit) | **done** (clean clippy, RustSec/npm clean) |
| B-02 accepted streams / B-03 polling accept | **done** (blocking streams, `mio` loop) |
| B-04 ambiguous commit outcome | **done** (WAL sync before response, durable receipts) |
| Client connection reuse | **done** (persistent `TcpStream` per client) |
| 2.1 WAL-backed commit + group commit | **done** |
| 2.4 Index consistency | **done** (atomic sync + rollback; no rebuild-on-open yet) |
| 2.5 Crash recovery / temp sweep | **done** for WAL, checkpoint and index temp files |
| B-09 index scan works | **done** when the backend overrides `get_many`; default trait fallback still scans |
| B-10 atomic update/delete | **done** (staged mutations + executor rollback) |
| WAL retention | **done** (base-offset header, checkpoint-then-rotate) |
| B-17 range predicates | **done** for selective single-field intervals, with cost-based scan fallback |
| B-18 mutating scans above 65,536 docs | **done** for selective CRUD, with retained-document budgets and deadlines |
| B-19 missing checkpoint after WAL reclaim | **done** (reject incomplete recovery and require reopen after reclaim errors) |
| Power loss / Linux runtime | **blocked** (no rig, no WSL/Docker/VM) |
| TLS, rate limits, observability | **open** |
| Planner statistics, streaming iterators, limit pushdown | **done** for supported predicates with persistent storage |

---

## Phase 0 — Restore the gates (3–5 days)

| Task | Acceptance |
|---|---|
| Fix `clippy::assert_is_empty` (6 sites) | `cargo clippy --workspace --all-targets -- -D warnings` passes |
| Declare `rust-version` (MSRV) and test it | CI matrix includes MSRV |
| Add `cargo audit` + `cargo deny` | gates green |
| Remove unused `nova-buffer`/`nova-transaction` harness deps, `authors` warning | clean manifest |
| Add regression tests **that fail today** | see Phase 1/2 acceptance |

---

## Phase 1 — P0 correctness and connection reliability (1–2 weeks)

| ID | Fix | Files | Acceptance |
|---|---|---|---|
| B-05 | `contains`/`in` on missing/null → `false` | `nova-executor/src/evaluate.rs` | semantics 43/43 |
| B-06 | `NovaId` literal + string coercion for `_id` | `nova-query/src/{lexer,parser}.rs`, `evaluate.rs` | two `_id` cases pass |
| B-02 | `stream.set_nonblocking(false)` after accept (or blocking accept loop) | `nova-server/src/lib.rs:142,176-201` | `accept_mode.exe` reads after 100 ms idle; 1,000 inserts @16T → 0 failures |
| B-03 | Remove polling; block on `accept()` | `nova-server/src/lib.rs` | point-read p50 < 1 ms |
| B-04 | Request IDs + commit-status query or idempotency keys; never error after commit | `nova-server/src/protocol.rs`, `persistent.rs` | 1,000 inserts → docs on disk == acknowledged successes |
| Client | Connection pool / keep-alive | `nova-client/src/lib.rs` | ≤ 1 connection per thread; no `WinError 10048/10060` |

**Gate:** 1K load with 16 threads completes with zero failures and no writes applied after an error response.

---

## Phase 2 — Replace snapshot-per-statement persistence (3–4 weeks)

This is the main engineering effort.

| Task | Detail |
|---|---|
| 2.1 WAL-backed commit | Reuse `nova-wal`: append `Insert/Update/Delete` record, `sync_data` on commit, group-commit for throughput. Replay on open. |
| 2.2 In-place page updates | `StorageEngine` must update/delete pages and maintain free space in O(1)–O(log n); stop rewriting the file. |
| 2.3 One storage abstraction | `PersistentDatabase` wraps `StorageEngine` (not `MemoryBackend`); `IndexedBackend` layered on top. Delete the `MemoryBackend` clone-per-write path. |
| 2.4 Index consistency | Persist index + data atomically; on open, verify/rebuild indexes; delete stale index files (B-07). |
| 2.5 Crash recovery | WAL replay, temp-file sweep (B-12), checksum mismatch → rebuild (B-15). |
| 2.6 Durability mode | `fsync=on` default; group commit; honest documentation of the loss window in `fsync=off`. |

**Acceptance (hard numbers):**

| Metric | Today | Target |
|---|---:|---:|
| Single insert @1K | 602 ms | < 1 ms |
| Single insert @10K | 40.9 s | < 1 ms |
| Single insert @100K | ~46 min (extrapolated) | < 1 ms |
| Load 10K | blocked | > 20,000 docs/s |
| Load 1M | blocked | > 20,000 docs/s |
| Crash mid-commit | atomic but 32 KB orphan | replay/rollback, zero orphans |
| Power loss | unverified | 0 acknowledged writes lost |

---

## Phase 3 — Execution and index correctness (2–3 weeks)

| ID | Fix | Acceptance |
|---|---|---|
| B-09 | `scan_index` yields from index leaves; no `inner.scan()` fallback | examines ≤ matches + small constant |
| B-10 | Statement-level atomic update/delete (stage or undo log) | injected failure leaves 0 partial mutations |
| — | Streaming iterators instead of `Vec<Document>` | 1M scan RSS bounded; p50 < 100 ms |
| — | Limit pushdown + response budgeting | `limit 20` never materializes the collection |
| — | Planner statistics (cardinality, histograms) | cost-based index choice |

---

## Phase 4 — Server concurrency and security (3–4 weeks)

| Task | Acceptance |
|---|---|
| Tokio accept loop, task per connection, no polling | 16T QPS ≥ 10× 1T on reads |
| `RwLock`/sharded backend; writes serialized only at commit | write throughput scales with group commit |
| Request pipelining + connection reuse | > 10× client throughput, no port exhaustion |
| TLS (`rustls`), refuse non-loopback without it | plaintext token impossible |
| Per-query deadline + cancellation into executor | a 1M scan cannot block other clients |
| Rate limiting / quotas per token | sustained abuse capped |
| Audit log (JSON lines), `/metrics`, `/health` | operator can trace principal/command/outcome |
| Token hashing at rest, expiry/rotation, constant-time compare | session hygiene |

---

## Phase 5 — Features after the foundation is sound

| Feature | Crate | Effort |
|---|---|---|
| Replication (Raft) | `nova-replication` (new) | high |
| Distributed transactions | `nova-transaction` (exists, unused) | high |
| Backup/restore + PITR from WAL | `nova-server`, `nova-wal` | medium |
| Change streams | `nova-server` | medium |
| Vector search | `nova-index`, `nova-intelligence` | medium |
| Encryption at rest | `nova-storage` | medium |
| Schema validation (optional) | `nova-schema` (new) | low |

---

## Dependency graph

```
Phase 0 (gates)
   └─ Phase 1 (P0 correctness + connections)
        └─ Phase 2 (WAL / in-place storage)   <-- critical path
             ├─ Phase 3 (execution/index)
             └─ Phase 4 (async server + security)
                  └─ Phase 5 (features)
```

Phase 2 must land before Phase 3/4 performance claims are meaningful: an async server in front of a 40-second write is still a 40-second write.

---

## Score gates (definition of done)

| Gate | Metric | Target |
|---|---|---|
| G1 | 1K load, 16 threads | 0 failures, all acknowledged |
| G2 | Insert @100K | p50 < 1 ms |
| G3 | Load 1M | > 20,000 docs/s |
| G4 | Point read p50 | < 0.5 ms |
| G5 | Crash during commit | 0 corruption, 0 orphan temp, 0 lost acknowledged writes |
| G6 | Semantics | 43/43 |
| G7 | 16T read QPS | > 10× 1T |
| G8 | CI | fmt + build + test + clippy + audit green |

### Baseline against the gates (2026-12-14, Windows host)

The [follow-up report](B1718_REPORT.md) tracks the same indexed workloads
and separately records scans, failures, and embedded batching.

| Gate | Result | Evidence |
|---|---|---|
| G1 | **pass**: 0 load failures at 1K/10K/100K/1M | `results/remediation/novadb-server-*.jsonl` |
| G2 | **not met** on a single synchronous statement (3.9 ms in-process at 10K); batched commits reach 67–68k docs/s | `results/remediation/phase1-storage.csv` |
| G3 | **not met over TCP** (5,153 docs/s unindexed, 4,650 indexed); **met batched in-process** (68,496 docs/s) | same |
| G4 | **met with an index** (0.076 ms p50 at 1M); **not met unindexed** (709.5 ms) | `novadb-server-1000000-indexed.jsonl` |
| G5 | **partially met**: 5/5 process kills recover every acknowledged commit, 0 leftovers; power loss untested | `process-kill.json` |
| G6 | **pass** 43/43 | `semantics.jsonl` |
| G7 | **not met**: 1K 16T/1T = 4.4×, 1M indexed = 4.3× | `summary.json` concurrency cells |
| G8 | **pass** (fmt/build/test/clippy/audit) | remediation report §2 |

---

## Effort estimate

| Phase | FTE-weeks |
|---|---:|
| 0 | 1 |
| 1 | 3 |
| 2 | 10 |
| 3 | 5 |
| 4 | 6 |
| 5 | 8+ |

**≈ 25 engineer-weeks (6 months for 1–2 engineers)** to reach a defensible beta. Until Phase 2 completes, the honest positioning is "single-node, ≤1K documents, experimental".

---

## Next steps after the planner and durability follow-up

1. Verify recovery on Linux and a controlled power-loss target.
2. Add native TLS, per-token quotas, and operator audit logging.
3. Profile sustained mixed read/write workloads and measure durable TCP batches separately.
4. Add a size- or time-based checkpoint policy and track staging memory.
