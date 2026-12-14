# BENCHMARK_REPORT.md - Competitive Results (re-run on `D:\workspace\novabase`)

The [planner and durability follow-up](B1718_REPORT.md) contains the current
load, latency, and memory evidence. Measurements below document the baseline.

> **Remediated build (2026-12-14):** this report describes the pre-remediation snapshot.
> The shipped worktree now sustains 5.1–5.9k docs/s over TCP from 1K to 1M records (1M:
> 5,153 docs/s, 194 s, zero load failures) and 68k docs/s batched in-process, with WAL commits
> and crash-safe reclamation. Load/latency numbers below are superseded; see
> **REMEDIATION_REPORT.md** §3 and `results/remediation/` for current data.

**Audit date:** 2026-12-14
**Repository:** `D:\workspace\novabase` @ `ae2507a9ae1cac53df44880e4bef972d5b647f65` (dirty worktree, uncommitted persistence/server changes)
**Host:** same Windows machine as the 2026-12-13 run; 6 engines; release builds; isolated temp databases.

> **Why this is a re-run.** The earlier audit measured a separate checkout.
> For this baseline, a standalone `nova-server` with snapshot-per-statement
> persistence and mandatory bearer authentication replaced the embedded
> memory server. The accept loop also changed. Only NovaDB was re-measured.
> The other engines reuse their 2026-12-13 results. A fresh SQLite 100K control
> recorded 421,940 inserts/s, 14% below the 492,611 inserts/s baseline.

---

## 1. Headline result

NovaDB's new persistence model is **crash-atomic but catastrophically slow**: every `insert` / `update` / `delete` clones every document, rebuilds every index in a fresh temp directory, writes the entire database to a new page file, fsyncs it, and renames it over the old snapshot.

| Dataset size | Measured single-statement write |
|---|---|
| 100 docs | **19.0 ms** |
| 1,000 docs | **601.9 ms** |
| 10,000 docs | **40,908.6 ms (40.9 s)** |
| 100,000 docs | **≈46 min** (extrapolated) |
| 1,000,000 docs | **≈2.2 days** (extrapolated) |

At 1,000 documents the server loads **5.9 docs/s**; SQLite does **500,000**. The engine is unusable for any dataset that does not fit in a few thousand documents.

---

## 2. Method

- Identical dataset generator for every engine: `name`, `age = 18+(i*7)%60`, `score = (i*37)%100`, `active = i%3==0`, `city="Pune"`.
- Ground truth computed independently: `score==42` → 10/1,000; 100/10,000; 1,000/100,000; 10,000/1,000,000.
- Sizes: 1K, 10K, 100K, 1M. NovaDB server only reached 1K (see §5).
- Latency: p50/p95/p99 over 100–300 operations. Concurrency: 1/4/8/16 client threads.
- Durability settings: comparison engines use their fast benchmark configs; durability is reported separately in `durability*.json`.
- Baseline values reused from `audit/results/competitive/*.json` (2026-12-13, same host), plus `sqlite-100000-control.json` run today.

---

## 3. Load throughput (documents/second)

| Engine | 1K | 10K | 100K | 1M |
|---|---:|---:|---:|---:|
| **NovaDB server (persistent)** | **6** | blocked | blocked | blocked |
| SQLite | 500,000 | 588,235 | 492,611 | 452,694 |
| PostgreSQL | 50,000 | 51,546 | 51,440 | 30,110 |
| MongoDB | 47,619 | 156,250 | 162,602 | 152,277 |
| Redis | 33,333 | 35,211 | 30,460 | 22,175 |
| DuckDB | 1,504 | 208,333 | 925,926 | 2,570,694 |

At 1K, NovaDB is **85,200× slower than SQLite**, **8,500× slower than PostgreSQL**, **8,100× slower than MongoDB**, **5,700× slower than Redis**, and **256× slower than DuckDB** — and its gap widens with size because write cost is O(n) per statement rather than O(1).

---

## 4. Query latency p50 (ms) at 1,000 documents

| Engine | Point read | Indexed equality | Indexed range | Full scan | Update | Delete |
|---|---:|---:|---:|---:|---:|---:|
| **NovaDB server** | **10.6** | 10.6 | 10.8 | 11.0 | **503.7** | **565.7** |
| SQLite | 0.004 | 0.004 | 0.005 | 0.032 | 0.024 | 0.034 |
| PostgreSQL | 0.087 | 0.087 | 0.087 | 0.186 | 0.106 | 0.084 |
| MongoDB | 0.282 | 0.282 | 0.282 | 1.168 | 0.401 | 0.342 |
| Redis (manual ZSET) | 0.107 | 0.107 | 0.107 | n/a | 0.264 | 0.252 |
| DuckDB | 0.524 | 0.524 | 0.524 | 0.444 | 2.516 | 1.773 |

Ratio at 1K: point read **2,650× slower than SQLite**, **122× slower than PostgreSQL**, **38× slower than MongoDB**. Update is **4,750×** slower than PostgreSQL and **21,000×** slower than SQLite.

The 10.6 ms point-read floor is almost entirely the server's accept loop (`poll_interval = 10 ms` + `thread::sleep`). The in-process engine answers the same query in **0.3 ms**.

### 4.1 p95 / p99 (NovaDB, 1K)

| Operation | p50 | p95 | p99 |
|---|---:|---:|---:|
| Point read | 10.6 | 11.9 | 5,008.3 |
| Indexed equality | 10.6 | 11.6 | 13.9 |
| Indexed range | 10.8 | 11.7 | 12.4 |
| Full scan | 11.0 | 11.5 | 11.5 |
| Update | 503.7 | 724.4 | 751.4 |
| Delete | 565.7 | 763.4 | 769.3 |

The 5-second p99 is the client's connection timeout (`TcpStream::connect_timeout`): the per-query connection could not be established because the server's accept queue was saturated by slow writes.

---

## 5. NovaDB server run detail (1K, 16 load threads)

Raw: `audit/results/competitive/novadb-server-1000.jsonl`

```
load_seconds       170.333      load_rate        5.9 docs/s
load_failures      237 / 1000 (23.7%)
score_count        0             score_expected   10
count_seconds      5.012         (client timed out)
point              p50 10.6 ms, 3 errors, p99 5008 ms
update             p50 503.7 ms
delete             p50 565.7 ms
concurrency        1T 98.5 | 4T 355.8 | 8T 653.6 | 16T 905.4 QPS (7/160 errors)
load_error_samples os error 10060 (connect timeout), os error 5 (Access denied)
```

### 5.1 The `score_count=0` was a transport timeout, not a filter bug

After the load phase ended, a manual retry against the same on-disk database succeeded:

```
:collections      -> bench  945
bench.get { score == 42 } | limit 5 -> 4 documents in 50 ms (including CLI startup)
```

In-process executor checks are also correct at scale:

| Documents | `score == 42` expected | returned | time |
|---:|---:|---:|---:|
| 100,000 | 1,000 | 1,000 | 130.5 ms |
| 1,000,000 | 10,000 | 10,000 | 1,390.7 ms |

**Conclusion:** the filter is correct. The zero result in the benchmark was caused by the client-side 5 s timeout while the server was still draining queued writes. This retracts the earlier "100K correctness bug" claim (B-02 on the previous audit).

### 5.2 Durable write test (unplanned but decisive)

1,000 inserts were attempted; 237 returned errors; 945 documents were present after `SIGKILL` and restart.

```
acknowledged successes = 763
documents on disk      = 945
=> 182 statements that reported an error were nevertheless committed
```

The client cannot tell whether a failed write was applied. There are no request IDs, idempotency keys, or transaction boundaries.

---

## 6. Why 10K/100K/1M NovaDB server runs are blocked

Not "timed out and skipped": blocked **by design**.

- A single write at 10K measured **40.9 s**.
- Loading 10K documents one statement at a time requires 10,000 full rewrites, the last of which is 40.9 s. Cost is quadratic; the run would take days.
- The 1K run already took 170 s and produced 237 failures.
- 100K/1M are therefore marked **blocked**, with per-write cost extrapolated from measured 100/1K/10K points (power-law exponent ≈1.83).

---

## 7. Concurrency

Read QPS by client threads (1K dataset):

| Threads | NovaDB | SQLite | PostgreSQL | MongoDB | Redis |
|---:|---:|---:|---:|---:|---:|
| 1 | 98 | 175,445 | 10,167 | 3,147 | 9,066 |
| 4 | 356 | 163,562 | 14,586 | 6,084 | 8,227 |
| 8 | 654 | 43,666 | 12,617 | 5,743 | 7,423 |
| 16 | 905 | n/a | n/a | n/a | n/a |

NovaDB scales ~9.2× from 1→16 threads, but from a base 1,800× below SQLite's single thread. All writes are serialized behind one global `Mutex<B>`. At 16 threads, 7 of 160 requests failed.

---

## 8. Resource use

| Engine | RSS 1K | Disk 1K | Disk 100K | Disk 1M |
|---|---:|---:|---:|---:|
| NovaDB server | not measured | 0.14 MB | n/a | n/a |
| SQLite | 25.6 MB | 0.1 MB | 9.2 MB | 74.2 MB |
| PostgreSQL | 42.8 MB | 8.1 MB | 21.9 MB | 146.7 MB |
| MongoDB | 44.2 MB | 0.0 MB | 1.5 MB | 24.2 MB |
| Redis | 44.7 MB | 0.0 MB | 0.0 MB | 0.0 MB |
| DuckDB | 62.7 MB | 1.3 MB | 6.0 MB | 53.5 MB |

NovaDB's disk footprint is small because pages are compact, but each write duplicates the whole file and creates a ~32 KB orphan temp file on crash.

---

## 9. Durability

| Engine | Process kill | Power loss | Notes |
|---|---|---|---|
| NovaDB `PersistentDatabase` | **945/945 recovered** | **not guaranteed** | atomic rename; no directory fsync on Windows; unix-only dir sync |
| NovaDB `StorageEngine` | 400/400 recovered | **not guaranteed** | no fsync on insert; `sync_all()` only in `shutdown()` |
| NovaDB `IndexedBackend` | **index 1 / data 0 — FAILED** | failed | index persists, documents do not; recreate → "already exists" |
| SQLite (WAL NORMAL) | 20,000/20,000 | pass | integrity_check ok |
| SQLite (WAL FULL) | 20,000/20,000 | pass | integrity_check ok |
| MongoDB (journal) | 20,000/20,000 | pass | |
| DuckDB | 20,000/20,000 | pass | |
| PostgreSQL | **blocked** | blocked | durable-config probe timed out |
| Redis | **invalid** | invalid | AOF was not enabled in the probe |

NovaDB improves on the previous audit here: the on-disk snapshot *is* crash-atomic. But a mid-write kill leaves the aborted `.tmpXXXXXX` snapshot in the data directory forever, and there is no power-loss guarantee.

---

## 10. Correctness checks

| Check | Result |
|---|---|
| Repository tests | 137/137 pass |
| In-process `score==42` @100K | 1,000/1,000 pass |
| In-process `score==42` @1M | 10,000/10,000 pass |
| NovaQL semantics (43 cases) | **40 pass, 3 fail** |
| `contains` on missing field | **fails** (error instead of `false`) |
| `_id` equality with documented hex string | **fails** (0 rows) |
| Partial update/delete atomicity | **fails** (1 doc applied before error) |
| Index/data divergence after crash | **fails** (index 1, data 0) |
| Index scan examines all docs | **fails** (2,000 examined for 20 matches) |
| Torn index snapshot recovery | **fails** (hard `Corruption` error) |

---

## 11. Bottleneck attribution

| Bottleneck | Location | Evidence |
|---|---|---|
| Full-snapshot rewrite per statement | `crates/nova-executor/src/persistent.rs:88-100`, `161-202` | 19 ms→602 ms→40.9 s as N grows 100→1K→10K |
| Index rebuild per statement | `persistent.rs:22-32`, `crates/nova-executor/src/indexed.rs` | 128 indexed inserts/s; 700–800 ms per 100 |
| O(pages) page allocation | `crates/nova-storage/src/engine.rs:83-125` | batch cost 8.4 ms→85.9 ms per 100 as pages grow |
| 10 ms accept poll | `crates/nova-server/src/lib.rs:39`, `197-198` | 10.6 ms floor vs 0.3 ms in-process |
| One connection per query | `crates/nova-client/src/lib.rs:98` | 237 failures, `WinError 10060` |
| Non-blocking accepted socket on Windows | `crates/nova-server/src/lib.rs:142` (listener only) + no clear on accepted stream | `os error 10035 WouldBlock` after 100 ms idle |
| Global backend mutex | `crates/nova-server/src/lib.rs:145` | writes fully serialized; 16T gains only on reads |
| Full scan materializes all docs | `crates/nova-executor/src/backend.rs:147+` | 1.36 s scan at 1M; every query clones |
| Index scan falls back to full scan | `crates/nova-executor/src/indexed.rs::scan_index` | 2,000 docs examined for 20 matches |

---

## 12. Limitations (explicit)

- NovaDB server: only 1,000 documents. 10K/100K/1M are blocked by design, not "passed".
- NovaDB RSS not sampled; disk measured from the page file.
- PostgreSQL durability not verified; Redis durability run invalid.
- Comparison-engine numbers are reused from the same-host 2026-12-13 run; only SQLite was re-controlled today.
- Latency includes one TCP connect per query for NovaDB and the comparison drivers' native pooling; this is a property of each client, reported as shipped.

---

*Machine-readable source: `audit/results/summary.json`, `summary.md`, `durability*.json`, `competitive/*.json`, `engine-*.json`.*
