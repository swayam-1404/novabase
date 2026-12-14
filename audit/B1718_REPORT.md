# NovaDB planner, execution, and durability follow-up

Measured on 2026-12-14 in the Windows checkout at `D:\workspace\novabase`.
The comparison baseline is the remediated WAL-backed build in
[REMEDIATION_REPORT.md](REMEDIATION_REPORT.md). Historical results remain in
[`results/remediation`](results/remediation). This round's logs, test names,
and raw benchmark outputs are in [`results/b1718`](results/b1718).

## Changes

- **B-17.** The persistent planner estimates exact equality buckets and bounded
  index intervals. It intersects two bounds on the same field, chooses one
  selective access path for a conjunction, and evaluates the remaining checks
  in their original order. Mixed or missing types and legacy NaNs can force a
  scan to preserve NovaQL errors and ordering. Broad predicates can choose a
  scan on cost. Compound predicates work with existing single-field indexes.
  Rust consumers with exhaustive matches on `AccessPath` must handle the new
  primary-key and range variants.
- **Primary key.** Equality on the builtin `_id` seeks in the collection's
  existing ordered map. It needs no duplicate secondary structure or format
  change. Quoted equality and strict ordering keep their existing semantics.
- **B-18.** Reads, updates and deletes stream candidates. The document
  budget charges retained rows. Deadline checks are cooperative during
  traversal. A leading limit stops evaluation when the planner proves the
  predicate is total. Fallible predicates still check later rows so a limit
  cannot mask an error. Writes continue to stage before commit.
- **Memory and I/O.** Index visitors borrow candidate documents and preserve
  primary key order. Single-document buckets store their ID inline and simple
  comparisons use borrowed values. Group commit encodes each accepted record
  once, retains per-request validation and syncs the completed frame once.
- **B-19.** Reclamation installs the replacement file handle at rename.
  Reclamation errors require reopening the handle. Recovery rejects offsets
  earlier than the retained WAL so a missing checkpoint cannot silently open
  an incomplete database. WAL transaction format and durability settings stay
  compatible.

## 1,000,000-document measurements

Values are from single runs on the same host. TCP uses the original harness
and deterministic dataset, with 16 clients during load and three secondary
indexes built after load in the indexed configuration. Each read p50 comes
from 10 requests. Each mutation p50 comes from 5 requests. The earlier error
responses have no comparable mutation latency.

| TCP metric | Indexed baseline | Indexed final | Unindexed baseline | Unindexed follow-up |
|---|---:|---:|---:|---:|
| Durable load, docs/s | 4,650.2 | 5,011.3 | 5,152.6 | 4,581.2 |
| Failed inserts | 0 | 0 | 0 | 0 |
| Index build, s | 1.976 | 1.884 | — | — |
| Point p50, ms | 0.076 | 0.054 | 709.523 | 105.853 |
| Equality, limit 20, p50 ms | 19.733 | 0.092 | 573.600 | 0.363 |
| Range, limit 20, p50 ms | 411.373 | 0.092 | 446.325 | 294.226 |
| Active scan, limit 20, p50 ms | 323.717 | 0.079 | 467.704 | 0.131 |
| Update p50, ms | 1.198 | 1.414 | 5/5 errors | 283.644 |
| Delete p50, ms | 1.204 | 1.280 | 5/5 errors | 306.366 |
| Update and delete errors | 0/10 | 0/10 | 10/10 | 0/10 |
| Exact score count | 10,000 | 10,000 | 10,000 | 10,000 |
| Server working set peak, MiB | 1,392.8 | 1,178.3 | — | 1,023.2 |
| Server private peak, MiB | 1,423.6 | 1,205.3 | — | 1,046.3 |
| Short 1T / 4T point probe, QPS | 1,563 / 6,726 | 2,005 / 7,822 | 2.1 / 8.2 | 1,396 / 2,293 |

The [intermediate indexed planner run](results/b1718/novadb-server-1000000-indexed-planner.jsonl)
preceded the group-encoding change. It recorded 4,545.6 inserts/s, 0.079 ms
point, 0.085 ms equality, 0.089 ms range, 18.289 ms update and 1.187 ms delete
p50. Peak working set was 1,173.7 MiB. All operations succeeded. Update latency
varied between the intermediate and final runs. Final update and delete
p50 both remain above the indexed baseline.

The limited scan benefits from early termination. The unindexed age predicate
still walks the collection because the planner cannot establish that all
values are safely comparable. The short QPS probe makes two requests per
client at 1M and includes connection setup. At 1K, the original 16-thread
probe reports seven misses in both configurations because seven requested
keys fall in the 50-row suffix deleted earlier in the workload. All 1K
requests received a response and the server reported no query errors.

The offline checkpoint of the final TCP fixture reduced its WAL from
147,498,261 bytes to 16 bytes. The command, including WAL replay, took 6.562 s.
The server reopened from the checkpoint in 4.194 s and the normal CLI
reported the expected 999,995 rows after five deletes. No temporary files
remained. [Checkpoint and restart evidence](results/b1718/tcp-checkpoint-restart.json)

The [same-fixture selective range](results/b1718/selective-range.json) returned
the same eight documents in the same order before and after creating a
`name` index. It used both bounds and reduced p50 from **223.02650 ms to
0.03065 ms**, with 12 samples for each verified plan. The fixture retained
999,995 documents after the five TCP deletes.

| Embedded durable load with 256 documents per commit | Baseline | Follow-up |
|---|---:|---:|
| 10K load, docs/s | 72,828 | 90,243 |
| 100K load, docs/s | 67,398 | 87,952 |
| 1M load, docs/s | 68,496 | 85,755 |
| Checkpoint, s | 3.451 | 2.622 |
| Reopen after checkpoint, s | 3.611 | 3.175 |
| Indexed point p50, ms | 0.00110 | 0.00140 |
| WAL after checkpoint | 16 bytes | 16 bytes |

The embedded workload confirms the 20,000 durable batched-insert target and
verifies all 1M rows after reopening. Both embedded runs used one sync per
batch. The TCP driver issues one request per insert and the server may group
simultaneous inserts. Its measured rate was 4,581–5,011 docs/s. These
single-run timings cannot attribute the rate change to one optimization.
Embedded load took 0.111 s at 10K, 1.137 s at 100K, and 11.661 s at 1M.

## Competitive workload

The original control workloads ran at 1K, 10K, 100K, and 1M against
SQLite 3.53.4, MongoDB 9.0.9, and PostgreSQL 18.7. All twelve controls
matched their expected row, score, age, and activity counts. The original
presets use batched writes and SQLite WAL with `synchronous=NORMAL`,
MongoDB `w=1` with journaling unrequested, and PostgreSQL
`synchronous_commit=off`. NovaDB TCP uses individually submitted statements
with durable acknowledgements. Load and write-latency ranks describe these
configured workloads. Vendor controls also project only the name for point
reads and count all matches in the scan test. NovaDB returns documents in
both cases, with a limit of 20 for the scan. The dataset uses the same name,
age, score and active distributions. The TCP fixture fixes city to Pune
while the control fixture rotates city values.

| 1M metric | NovaDB indexed | SQLite | PostgreSQL | MongoDB | NovaDB rank before → after |
|---|---:|---:|---:|---:|---:|
| Load, s | 199.547 | 2.305 | 20.741 | 5.246 | 4 → 4 |
| Point p50, ms | 0.054 | 0.008 | 0.102 | 0.321 | 2 → 2 |
| Equality p50, ms | 0.092 | 0.020 | 0.213 | 0.410 | 4 → 2 |
| Range p50, ms | 0.092 | 0.021 | 0.101 | 0.392 | 4 → 2 |
| Update p50, ms | 1.414 | 0.070 | 0.150 | 0.584 | 3 → 4 |
| Delete p50, ms | 1.280 | 0.035 | 0.089 | 0.476 | 3 → 4 |

The scan and concurrency probes use different workloads and are excluded from
the rankings. [All sizes and metrics](results/b1718/summary.md)

## Verification

| Check | Observed result and evidence |
|---|---|
| Rust workspace tests | **162 passed**, zero failed or ignored. [Named tests](results/b1718/test-list.txt) and [complete output](results/b1718/workspace-tests.txt) |
| Added regressions | Left-to-right compound errors and interval order, sparse mutations over 65,536 rows, timeout and retained-budget failures, NaN ordering from legacy pages, reclaimed WAL with missing or stale checkpoint |
| Fixed-seed robustness | Workspace tests cover NovaQL parser and NBF totality, reference-model writes across recovery, persistent connections, durable retry receipts, and 160 increments from 16 writers verified after reopening |
| Semantics | **43/43**. [Cases and outcomes](results/b1718/semantics.jsonl) |
| Statement and index atomicity | **6/6**. [Fault cases and outcomes](results/b1718/atomicity.jsonl) |
| Forced process termination | **5/5** reopened with every reported commit and zero temporary files. The recorded trials recovered 0–10 additional fully committed rows after the last progress message. [Trial counts](results/b1718/process-kill.json) |
| Formatting and release build | Both passed. [Release build log](results/b1718/release-build.txt) |
| Clippy | Workspace and separate audit harness passed with warnings denied. [Workspace log](results/b1718/clippy.txt), [harness log](results/b1718/audit-harness-clippy.txt) |
| Linux target | Compile passed. [Log](results/b1718/linux-compile.txt) |
| RustSec | Engine lockfile had zero findings with the [local advisory snapshot](results/b1718/advisory-db-revision.txt). Studio still has informational advisories including the Linux GLib unsoundness finding. [Engine scan](results/b1718/engine-advisories.json), [Studio scan](results/b1718/studio-advisories.json) |

The Windows host can validate process termination and simulated crash windows.
WSL initialization failed and no Linux runtime was available. Controlled
power-loss testing needs a suitable target. The 1M measurements
establish the observed correctness for this dataset, plus bounded reads and
sparse mutations. Sustained mixed workloads and different document shapes
remain outside that measurement. [Runtime inventory](results/b1718/linux-runtime-inventory.txt)

## Readiness score

Engineering assessment using the original ten equal-weight categories in
[AUDIT_REPORT.md](AUDIT_REPORT.md#5-scorecard). Scores are judgments out of 10.

| Dimension | Initial | Current | Reason |
|---|---:|---:|---|
| Correctness | 6.0 | 8.5 | Semantics, error order, atomicity and 1M target counts verified |
| Reliability | 3.0 | 8.0 | Zero observed failed inserts or CRUD in both new 1M runs, durable receipts |
| Durability | 5.0 | 8.0 | WAL sync, fail-closed recovery and tested process kills. Physical power loss remains unverified |
| Security | 3.5 | 5.5 | Auth, role gates and deadlines. Native TLS, token quotas, and operator audit logs are open |
| Concurrency | 2.0 | 6.5 | Persistent connections, concurrent readers, grouped writes. Long scans and durable writes still contend |
| Performance | 1.0 | 8.0 | Indexed reads and embedded batches meet targets. TCP load and unindexed scans remain bottlenecks |
| Scalability | 0.5 | 7.5 | Reliable sparse CRUD at 1M and lower memory. Data and indexes remain memory-resident |
| Maintainability | 5.5 | 7.0 | Shared scan path and green lint. Multiple legacy storage APIs remain |
| Test coverage | 4.5 | 8.5 | Workspace, semantic, fault, recovery, and scale evidence. Linux runtime and power-loss coverage are open |
| UX | 4.0 | 6.0 | Server and checkpoint commands documented. Studio runtime was outside the engine pass |
| **Total** | **35/100** | **73.5/100** | Suitable for a scoped single-node Windows pilot. Production readiness remains open |

Additional work includes a checkpoint policy, stronger memory accounting
for sort and mutation staging, mixed-workload contention profiling, and a
bulk TCP path if the 20K target must hold for network workloads. The
standalone legacy index API still detects a torn index snapshot without
rebuilding it. Remote use relies on a loopback listener and encrypted tunnel.

## Reproduction

Run PowerShell commands from `D:\workspace\novabase`. Each load creates a
fresh isolated fixture. The release benchmarks should run sequentially.

```powershell
. ./audit/scripts/env.ps1
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo check --locked --workspace --target x86_64-unknown-linux-gnu
./audit/scripts/run-b1718.ps1 -Documents 1000000 -Mode indexed
./audit/scripts/run-b1718.ps1 -Documents 1000000 -Mode unindexed
./audit/scripts/check-b1718-recovery.ps1
```

For the separate selective range, reuse the run's disposable unindexed database
path. This adds an index to that fixture. For an embedded load, provide a fresh
directory and build the same `durable_load` example used for the baseline.

```powershell
cargo run --locked --release --manifest-path audit/harness/Cargo.toml --bin bench_plan -- <unindexed-fixture>
cargo run --locked --release -p nova-executor --example durable_load -- <fresh-fixture> 1000000 256
```

The control runner starts isolated loopback MongoDB and PostgreSQL servers
using the audit tool paths. Use a Python environment with `psutil`,
`psycopg`, and `pymongo`. The first launch on this host detected the missing
`psutil` dependency. Dependencies were then installed into a temporary
Python target directory and all twelve runs completed.

```powershell
node audit/scripts/run-b1718-controls.cjs
python audit/bench/aggregate.py audit/results/b1718 audit/results/b1718
```
