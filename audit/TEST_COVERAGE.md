# TEST_COVERAGE.md - Test Suite Analysis (D: worktree)

The [current verification record](B1718_REPORT.md#verification) enumerates
162 workspace tests and the latest semantics, atomicity, and recovery probes.

> **Remediated build (2026-12-14):** the suite is now 153 tests, adds WAL reclamation crash
> windows, atomic index-sync rollback, data/index rollback and durable page APIs, and passes
> `clippy -D warnings`. See **REMEDIATION_REPORT.md** §1–2 for the new coverage.

**Audit date:** 2026-12-14
**Target:** `D:\workspace\novabase` @ `ae2507a9ae1cac53df44880e4bef972d5b647f65` (dirty worktree)

---

## 1. Repository test suite: 137 passing

`cargo test --workspace` → **137 passed, 0 failed** (32 test binaries, integration + doc tests included).

| Crate | Tests | Focus |
|---|---:|---|
| `nova-core` | 36 | `NovaId`, `NovaValue`, documents, timestamps |
| `nova-nbf` | 11 | Binary encode/decode round-trips |
| `nova-query` | 15 | Lexer, parser, AST |
| `nova-executor` | 8 | `MemoryBackend`, `IndexedBackend`, evaluation |
| `nova-storage` | 15 | Page manager, engine, reopen |
| `nova-index` | 10 | B+tree insert/lookup/range |
| `nova-intelligence` | 15 | Recommendation/evaluation helpers |
| `nova-server` | 3 | Protocol, auth, `:collections`, TCP round-trip |
| `nova-auth` | 3 | Users, roles, sessions |
| `nova-client` | 2 | Client round-trip |
| `nova-planner` | 3 | Plan selection |
| `nova-wal` | 3 | WAL primitives (unused by server) |
| `nova-buffer` | 3 | Buffer pool primitives (unused by server) |
| `nova-transaction` | 3 | Transaction primitives (unused by server) |
| integration | 3 | End-to-end workload + snapshot reopen/rollback |

**Notable new test:** `page_database_reopens_indexes_and_discards_a_failed_write` covers snapshot reopen, index restore, rollback of a failed oversized update, and `explain` showing `IndexScan`. It does **not** cover process crash, power loss, concurrency, or datasets above a handful of documents.

---

## 2. Audit harness suites

### 2.1 NovaQL semantics — 43 cases, 40 pass / 3 fail

`audit/harness/src/bin/semantics.rs`, raw: `audit/results/semantics.jsonl`

| Category | Cases | Failures |
|---|---:|---|
| Basic CRUD | 8 | 0 |
| Equality filters | 6 | 0 |
| Range filters | 4 | 0 |
| Null / missing | 5 | 0 |
| Contains / In | 4 | **1** (`contains` on missing field) |
| Sort / limit / projection | 6 | 0 |
| Update / delete | 4 | 0 |
| Nested / dot path | 4 | 0 |
| `_id` addressing | 2 | **2** (string equality returns 0 rows) |

### 2.2 Atomicity and index — 5 cases, all confirm defects

`audit/results/atomicity.jsonl`

| Case | Observed |
|---|---|
| `update-partial-failure` | 1 of 3 documents updated before error |
| `delete-partial-failure` | 1 of 3 documents deleted before error |
| `index-failure-divergence` | data 2, in-memory index 1, durable index 0 |
| `index-scan-examines-all-documents` | 2,000 examined for 20 matches |
| `index-torn-snapshot-no-recovery` | `Corruption("index checksum mismatch")` |

### 2.3 Persistence probes (`persist_probe`)

| Mode | What it proves |
|---|---|
| `snapshot` | snapshot write cost vs N (19 ms → 602 ms → 40.9 s) |
| `open` | open time, read time, **single-statement write time** at size N |
| `load` | end-to-end insert rate |
| `loop` | crash-during-write harness |
| `query` | executor correctness at 100K / 1M (1,000/1,000, 10,000/10,000) |
| `lock` | exclusive lock rejects a second opener |

### 2.4 Crash probes

`storage_crash.exe`: `storage-write/reopen` (400/400), `index-write/reopen` (index 1, data 0), `index-recreate` ("already exists").
`persist_probe loop` + kill: 200 → 240 docs, no torn snapshot, 32 KB orphan temp file.

### 2.5 Windows accept-mode probe

`accept_mode.exe`: an accepted socket that the client leaves idle 100 ms returns `WouldBlock` (os error 10035) — proves non-blocking accept inheritance.

---

## 3. Coverage gaps

| Area | State | Risk |
|---|---|---|
| Concurrency correctness | **none** | races between `Mutex`, snapshot swap and index temp dirs are untested |
| Crash / power-loss recovery | **none in repo tests** | only audit probes; no CI gate |
| Scale correctness | **none in repo** | 100K/1M correctness only in the audit harness |
| Snapshot format fuzzing | **none** | hand-written decoder, checksum only |
| Protocol fuzzing | **none** | length fields, partial frames |
| Query deadline / cancellation | **none** | feature does not exist |
| Auth bypass / rate limiting | **none** | only happy-path tests |
| Property tests (proptest) | **none** | invariants unverified |
| `cargo audit` / `cargo deny` | **not run** | supply-chain gate absent |
| Benchmark regression | **none in CI** | the O(n) write blow-up was never caught |

Estimated line coverage ≈ **65%** overall; the highest-risk code (`persistent.rs` commit path, accept loop, snapshot reader) is exercised only by a handful of tests.

---

## 4. CI gate status

| Gate | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | **PASS** |
| Build | `cargo build --workspace --release` | **PASS** |
| Test | `cargo test --workspace` | **PASS (137)** |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | **FAIL** (6 × `clippy::assert_is_empty`) |
| Supply chain | `cargo audit` / `cargo deny` | **NOT RUN** |
| MSRV | `rust-version` | **NOT DECLARED** |

The clippy failure is toolchain drift (assertions written before the lint existed), not a logic bug — but it means CI is red and nobody noticed.

---

## 5. Tests that must be added (in priority order)

| Priority | Test | Catches |
|---|---|---|
| P0 | Write cost is O(1): insert into 10K docs under 50 ms | B-01 (would fail today) |
| P0 | 1,000 inserts with 16 threads → 0 failures, all acknowledged | B-02 |
| P0 | Point-read p50 < 1 ms | B-03 |
| P0 | Error response never accompanies a committed write | B-04 |
| P0 | `contains` on missing field returns false | B-05 |
| P0 | `_id == "hex"` returns the document | B-06 |
| P1 | Crash during commit → reopen consistent, no orphan temp | B-12 |
| P1 | Index/data consistency after restart | B-07 |
| P1 | Index scan examines ≤ matches + k | B-09 |
| P1 | Failed update/delete leaves no partial mutations | B-10 |
| P2 | Property tests: snapshot round-trip, parser round-trip | format/parser |
| P2 | `cargo-fuzz` on protocol + snapshot decoder | crashes |
| P3 | 1M-document soak with RSS/latency assertions | regressions |

---

## 6. Verdict

**Test coverage score: 4.5 / 10.** The unit tests are clean, fast and pass, and there is one good new persistence integration test. But the two defining properties of a database — *durable writes at scale* and *correct behaviour under concurrency and crash* — have essentially no automated coverage, and a broken clippy gate means CI would not have stopped the regressions this audit found.
