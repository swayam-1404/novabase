# NovaDB Audit Progress Checklist

Audit started: 2026-12-13 · **Remediation pass: 2026-12-14**
Commit under audit: `ae2507a9ae1cac53df44880e4bef972d5b647f65` (dirty worktree, uncommitted remediation)
Host: Windows, Rust 1.100.1, GNU toolchain (MSVC linker absent)

Status legend: `[x]` complete, `[~]` in progress, `[ ]` not started, `[!]` blocked.

The [planner and durability follow-up](B1718_REPORT.md) records B-17 through
B-19, the 162-test gate, new competitive runs, and the current readiness
score. The earlier remediation pass and its baseline remain below.

## Phase 0 — Repository and environment

- [x] Confirm `D:` and `C:` checkouts are at the same commit
- [x] Inventory the differing worktree (`persistent.rs`, `nova-server/main.rs`, server/auth/backend changes)
- [x] Read the shipped persistence, server, auth, executor, storage and client paths
- [x] Record toolchain and environment limitations
- [x] Isolated audit layout under `D:\workspace\novabase\audit`
- [x] Copy tooling; retarget `env.ps1` to `D:`

## Phase 1 — Build and static gates

- [x] `cargo fmt --all -- --check` (pass)
- [x] `cargo build --workspace --release` (pass)
- [x] `cargo test --workspace` (pass, **153 tests**)
- [x] `cargo clippy --workspace --all-targets -- -D warnings` (pass)
- [x] `x86_64-unknown-linux-gnu` cross-check (compile only; not runtime) — `cargo check --workspace --target x86_64-unknown-linux-gnu` exit 0 on the GNU toolchain (2026-12-14)
- [x] Engine RustSec audit (0 vulnerabilities; informational warnings only)
- [x] Studio `npm audit` (0 vulnerabilities)
- [ ] Studio frontend/backend runtime build (not re-run)

## Phase 2 — Parser and language robustness

- [x] Curated grammar/semantic suite (43/43 pass)
- [ ] Randomized malformed-input campaign
- [ ] Deep-nesting / stack-exhaustion campaign
- [ ] Adversarial Unicode cases

## Phase 3 — CRUD and query correctness

- [x] CRUD lifecycle (semantics suite)
- [x] Predicate truth table up to 1M documents (`score==42`: 1,000/1,000 and 10,000/10,000)
- [x] Sort/limit/projection
- [x] Update/delete failure atomicity (injected failures roll back; 0 partial mutations)
- [x] Index planner differential correctness; indexed fetch only matching ids with an efficient `get_many`
- [x] DDL and duplicate/conflict behaviour
- [x] `_id` addressing and `contains` on missing field (fixed; semantics 43/43)

## Phase 4 — Storage, durability, recovery

- [x] WAL-backed commit with `sync_data` before acknowledgement
- [x] Group commit and durable receipts
- [x] Crash-safe WAL reclamation (base-offset header, checkpoint-then-rotate)
- [x] 1M WAL replay restart (3.73 s, exact counts, indexes rebuilt)
- [x] 1M checkpoint reclamation (147.5 MB → 16-byte header, exact counts after restart, no temp leftovers)
- [x] Atomic index snapshots (temp + fsync + rename)
- [x] Index/data rollback on sync failure
- [x] Explicit `append_durable` / `write_durable` page API
- [x] Process-kill / abrupt termination (5 trials: all reported commits recovered, 0 leftovers)
- [x] Torn WAL tail discarded; complete corruption rejected
- [x] Checkpoint ahead of WAL rejected
- [x] Concurrent writers / exclusive lock (second open rejected)
- [x] Write-amplification measurement (100/1K/10K→1M)
- [!] Power-loss simulation (no controlled rig; blocked)

## Phase 5 — Security and networking

- [x] Authentication and role matrix (auth mandatory)
- [x] Unauthenticated `:collections` and unauthenticated query rejection
- [x] Token transport documented (loopback + encrypted tunnel)
- [x] Protocol bounds and payload limit
- [x] Connection limits and persistent sessions with read timeouts
- [x] Event-driven `mio` accept loop; accepted sockets are blocking
- [ ] Native TLS (`rustls`)
- [ ] Per-token rate limits / quotas
- [ ] Auth bypass fuzzing

## Phase 6 — Performance, memory, endurance

- [x] In-memory CRUD/query benchmark (1K→1M)
- [x] Persistent engine insert/read benchmark (100→1M)
- [x] Indexed query benchmark (p50 0.0011 ms at 1M in-process)
- [x] TCP server latency/throughput/concurrency at 1K / 10K / 100K
- [x] TCP server 1M load (1,000,000 inserts, 0 failures, 5,153 docs/s unindexed; 4,650 docs/s with post-load indexes)
- [x] 1M update/delete with a matching index (0 errors, ~1.2 ms p50)
- [x] Competitive benchmarks vs SQLite/PostgreSQL/MongoDB/Redis/DuckDB
- [x] Durable-write probe (PostgreSQL blocked, Redis invalid, rest documented)
- [x] In-process 1M peak RSS sample (716 MiB)
- [x] Server RSS sampling under the 1M TCP load (peak 1,392.8 MiB working set)
- [ ] Long endurance run

## Phase 7 — Architecture, coverage, UX

- [x] Architecture/integration review of the new `PersistentDatabase` write path
- [x] Test coverage inventory and gap analysis
- [x] CLI/server UX review (`nova` client + `nova-server`, token required)
- [x] Documentation-vs-behaviour consistency (README updated for `nova-server`)
- [ ] Studio review (unchanged from previous audit; out of scope)

## Phase 8 — Reports and verdict

- [x] `REMEDIATION_REPORT.md` (new, authoritative for the remediated build)
- [x] `PROGRESS.md` refreshed
- [x] `FIX_ROADMAP.md` refreshed with resolved/open status
- [x] Earlier reports tagged with a remediation banner
- [x] `results/summary.json` + `summary.md` regenerated from `results/remediation/`

---

## Open items / explicit limitations

| Item | State |
|---|---|
| Linux runtime verification | **blocked**: no WSL, Docker, or Linux VM on this host |
| Actual power-loss durability | **blocked**: no controlled power-loss rig |
| PostgreSQL durability | blocked (not re-run) |
| Redis AOF durability | unverified (earlier probe had AOF disabled) |
| Native TLS | not implemented (loopback + encrypted tunnel only) |
| Per-token rate limits | not implemented |
| Studio runtime build | not re-run; Linux tree still carries informational `glib` advisory |
| B-17 unindexed scans / range indexes | open: equality indexes work; range predicates still scan; unindexed reads are 0.44–0.71 s at 1M |
| B-18 mutating scans above 65,536 docs | open: fails without a matching index (collection size checked before filtering); index workaround verified at 1M |
| Server memory at 1M | open: ~1.4 GiB working set |
| Fuzzing (parser, protocol, snapshot) | not run |
| Long endurance soak | not run |

## Corrections logged

- Retracted the previous "100K query correctness bug": the filter was correct; the zero result was a client timeout.
- Reclassified NovaDB durability: WAL commit is crash-atomic and reclaimable; process kills recover all reported commits. Power loss remains untested.
- Corrected competitor durability: PostgreSQL **blocked**, Redis **invalid**.
- Retracted the "index/data divergence is unfixable" finding: index publication now rolls back with the data mutation.
- Completed the 1M TCP load: 1,000,000 inserts in 194.1 s (5,153 docs/s) with zero load failures; `score==42` returned exactly 10,000/10,000. With post-load indexes the same load ran at 4,650 docs/s and the index build took 1.98 s.
- Added B-17/B-18 from that run: unindexed reads are scans (0.44–0.71 s at 1M) and unindexed `update`/`delete` fail when the collection exceeds 65,536 documents (the mutation scan checks collection size before filtering). Indexing `name`/`score` makes point reads 0.076 ms and update/delete 1.2 ms with zero errors.
- Server RSS at 1M under TCP load measured at 1,392.8 MiB peak (in-process sample was 716 MiB).
- Re-ran the Linux target as a compile check (`cargo check --workspace --target x86_64-unknown-linux-gnu`, exit 0); still not runtime evidence.
