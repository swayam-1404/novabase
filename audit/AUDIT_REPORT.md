# AUDIT_REPORT.md - NovaDB Adversarial Audit (re-run)

> **Remediated build (2026-12-14):** this report describes the pre-remediation snapshot.
> The shipped worktree now uses WAL group commit, atomic index snapshots, index/data rollback,
> crash-safe WAL reclamation, statement-level atomicity and an event-driven accept loop.
> Performance, durability and atomicity findings below are superseded; see
> **REMEDIATION_REPORT.md** and `results/remediation/` for current evidence.

**Audit date:** 2026-12-14
**Target:** `D:\workspace\novabase`
**Revision:** `ae2507a9ae1cac53df44880e4bef972d5b647f65` + uncommitted worktree changes
**Toolchain:** rustc/cargo 1.100.1, `stable-x86_64-pc-windows-gnu`, release builds
**Method:** source inspection, unit/integration gates, 43-case semantics suite, 5-case atomicity suite, crash/kill probes, competitive benchmarks vs SQLite/PostgreSQL/MongoDB/Redis/DuckDB, machine-readable evidence.

---

## 1. Executive summary

The `D:` worktree is a **different product** from the build audited on 2026-12-13. `nova serve` no longer exists; the shipped binary is `nova-server`, which stores data in an on-disk page snapshot and requires a bearer token. The change fixes the previous "everything is lost on restart" problem — the snapshot commit is atomic and survives `SIGKILL` — but it introduces a worse central defect:

> **Every statement rewrites the entire database.** A single insert into 10,000 documents takes **40.9 seconds**. Loading 1,000 documents through the server takes **170 seconds** and fails **23.7%** of the time.

NovaDB is therefore **not usable beyond roughly 100–1,000 documents**, and is **85,000× slower than SQLite** at loading 1K records. Query execution itself (filters, projection, sorting) is mostly correct — the in-memory executor returns the right 1,000/10,000 matches at 100K/1M — but two documented NovaQL behaviours (`contains` on a missing field, `_id` string lookups) are wrong.

**Verdict: EXPERIMENTAL PROTOTYPE — 3.5/10 (35/100). Not production-ready at any scale.**

---

## 2. What was re-measured vs reused

| Item | Status |
|---|---|
| Repository gates (fmt/build/test/clippy) | re-run on `D:` |
| `nova-server` 1K benchmark | re-run on `D:` |
| Persistence cost (100/1K/10K) | new measurements |
| Executor correctness at 100K/1M | new measurements |
| Crash / kill / lock probes | re-run on `D:` |
| Semantics 43 cases, atomicity 5 cases | re-run on `D:` |
| SQLite/PostgreSQL/MongoDB/Redis/DuckDB benchmarks | reused from 2026-12-13 (same host, engines unchanged); SQLite 100K control re-run today |
| PostgreSQL durable restart | **blocked** (timeout) |
| Redis durability | **invalid** (AOF was off) |
| NovaDB 10K/100K/1M server loads | **blocked by design** (O(n) write) |

---

## 3. Gate results

| Gate | Result |
|---|---|
| `cargo fmt --all -- --check` | **PASS** |
| `cargo build --workspace --release` | **PASS** |
| `cargo test --workspace` | **PASS — 137 tests** |
| `cargo clippy --workspace --all-targets -- -D warnings` | **FAIL — 6 errors** (`clippy::assert_is_empty`) |
| `cargo audit` / `cargo deny` | not run (not installed) |
| MSRV declared | no |

---

## 4. Headline measurements (NovaDB, 1K)

```
load                   170.333 s     = 5.9 docs/s      (237/1000 failures)
point read p50         10.591 ms      (p99 5,008 ms)
indexed equality p50   10.614 ms
indexed range p50      10.822 ms
full scan p50          11.018 ms
update p50             503.740 ms
delete p50             565.697 ms
concurrency            98 / 356 / 654 / 905 QPS @ 1/4/8/16 threads
single write @1K       601.9 ms
single write @10K      40,908.6 ms
```

Comparison at 1K: SQLite 500,000 docs/s, 0.004 ms point reads, 0.024 ms updates. NovaDB is **85,200× slower at load** and **~2,650× slower at point reads**, with **122×** worse latency than PostgreSQL.

---

## 5. Scorecard

| Dimension | Score | Justification |
|---|---:|---|
| Correctness | **6.0** | Executor filters correct at 1M; two documented NovaQL behaviours fail; partial update/delete; index scan is a full scan |
| Reliability | **3.0** | 23.7% insert failures, 5 s timeouts, 182 error-returning writes committed |
| Durability | **5.0** | Snapshot commit is crash-atomic; no power-loss guarantee; `IndexedBackend` loses data |
| Security | **3.5** | Argon2id, mandatory auth, RBAC, redaction; no TLS, no deadlines, no rate limits, no audit log |
| Concurrency | **2.0** | One global mutex, thread-per-connection, one connection per query |
| Performance | **1.0** | 40.9 s per write at 10K; 10.6 ms floor; 128 index inserts/s |
| Scalability | **0.5** | O(n) per write, O(n²) load; 10K impractical, 100K ≈ 46 min/write |
| Maintainability | **5.5** | Clean crates, good core types; three competing persistence stacks; dead WAL/buffer/transaction crates |
| Test coverage | **4.5** | 137 unit tests; no concurrency/crash/scale gates; red clippy |
| UX | **4.0** | Simple CLI + `:collections`; mandatory token friction; no server `serve` story; silent latency floor |
| **Average** | **3.5 / 10** | **35 / 100** |

**Classification rule:** a P0 in correctness/reliability/performance caps the product at "experimental" regardless of the average. Three P0s are open (B-01, B-02, B-04).

---

## 6. Findings

| ID | Sev | Finding | Evidence |
|---|---|---|---|
| B-01 | **P0** | Full-database rewrite per statement: 19 ms→602 ms→40.9 s at 100→1K→10K; O(n²) load | `bench_server-1000.jsonl`, `persist_probe` |
| B-02 | **P0** | 23.7% connection failures; per-query TCP; non-blocking accepted sockets on Windows (os error 10035) | `load_error_samples`, `accept_mode` |
| B-03 | **P0** | 10 ms accept poll sets a 10.6 ms floor on every query (engine: 0.3 ms) | p50/p95, `persist_probe open` |
| B-04 | **P0** | 182 error-returning writes were persisted; commit status ambiguous | 763 acked vs 945 on disk |
| B-05 | **P0** | `contains` on missing field errors instead of `false` | `semantics.jsonl` |
| B-06 | **P0** | `_id == "hex"` returns nothing (both documented forms) | `semantics.jsonl` |
| B-07 | P1 | `IndexedBackend`: index persists, data does not; recreate → "already exists" | `storage_crash` |
| B-08 | P1 | `StorageEngine` never fsyncs on insert; durability relies on OS cache | `engine.rs:83-169` |
| B-09 | P1 | Index scan examines all documents (2,000 for 20 matches) | `atomicity.jsonl` |
| B-10 | P1 | Failed update/delete leaves partial mutations | `atomicity.jsonl` |
| B-11 | P1 | Global mutex, thread-per-connection, no pipelining | 905 QPS @16T, 7 errors |
| B-12 | P1 | Crash leaves orphan `.tmp` snapshot (32 KB) forever | `audit\tmp\persist\crash` |
| B-13 | P1 | Plaintext tokens, no TLS, no query deadline, no rate limit | `SECURITY_REPORT.md` |
| B-14 | P2 | Clippy gate fails (6 × `assert_is_empty`) | clippy output |
| B-15 | P2 | Torn index snapshot is an unrecoverable `Corruption` error | `atomicity.jsonl` |
| B-16 | P3 | Manifest warnings; no MSRV; unused deps | `cargo` warnings |

Full reproduction and remediation: `BUG_REPORT.md`. Security detail: `SECURITY_REPORT.md`. Internal design: `ARCHITECTURE_REVIEW.md`.

---

## 7. Corrections to the previous audit

1. **Retracted: "100K query returns 0 rows (correctness bug)."** The filter is correct: in-process `score==42` returns 1,000/1,000 at 100K and 10,000/10,000 at 1M; a manual retry against the loaded server returned rows in 50 ms. The zero was a **client 5 s timeout** while the server drained queued writes. This is now a transport/reliability finding (B-02), not a correctness finding.
2. **Reclassified: "NovaDB server is MemoryBackend-only."** In this worktree the server is backed by `PersistentDatabase` (on-disk). Durability improved, write throughput collapsed.
3. **Corrected: "Redis durability passed."** The probe ran with `aof_enabled=0` against a dirty keyspace; the result is invalid and is no longer reported as a pass.
4. **Corrected: "PostgreSQL durability passed."** The durable-config probe timed out; it is **blocked**, not passed. PostgreSQL benchmark numbers were produced with `fsync=off` and are throughput-only.

---

## 8. What already works

- `cargo fmt`, release build, 137 unit/integration tests.
- Executor filter/projection/sort correctness up to 1M documents.
- Crash-atomic snapshot commit (no torn files), verified by killing mid-write.
- Exclusive database directory lock (second opener rejected).
- Mandatory bearer auth, Argon2id, dummy-hash timing defence, RBAC, redacted secrets.
- `:collections` catalog with size checks and newline rejection.
- `StorageEngine` survives a process kill (400/400) via OS cache.
- Competitive drivers produced consistent, independently validated results for all five comparison engines.

---

## 9. Verdict

| | |
|---|---|
| **Classification** | **Experimental prototype** |
| **Score** | **3.5 / 10 (35 / 100)** |
| **Production-ready** | **No** |
| **Recommended use** | Learning/embedded experiments with ≤1,000 documents, loopback only |
| **Blocking issues** | B-01 (write amplification), B-02 (connection reliability), B-04 (commit ambiguity), B-05/B-06 (query semantics) |
| **Earliest defensible beta** | After Phase 2 of `FIX_ROADMAP.md` (WAL + in-place pages): ≈6 months with 1–2 engineers |

NovaDB has good bones — clean core types, a working parser/executor, solid auth primitives, and a genuinely crash-atomic commit. It does not have a usable storage engine or network server yet. Fix the write path before anything else.

---

## 10. Artifacts

| File | Contents |
|---|---|
| `BENCHMARK_REPORT.md` | Full competitive tables, ratios, bottleneck attribution |
| `BUG_REPORT.md` | P0–P3 register with repro/expected/actual/remediation |
| `SECURITY_REPORT.md` | Auth/TLS/DoS/at-rest/logging assessment |
| `ARCHITECTURE_REVIEW.md` | Crate topology, shipped write/read paths, debt |
| `TEST_COVERAGE.md` | Test inventory, gaps, CI gates, required tests |
| `REPRODUCTION_GUIDE.md` | Exact commands for every result |
| `FIX_ROADMAP.md` | Phased plan with hard acceptance numbers |
| `results/summary.json`, `summary.md` | Machine-readable aggregate + tables |
| `results/competitive/*`, `durability*.json`, `engine-*.json`, `semantics.jsonl`, `atomicity.jsonl` | Raw evidence |
| `PROGRESS.md` | Audit checklist and open items |
