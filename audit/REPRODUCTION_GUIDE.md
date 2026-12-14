# REPRODUCTION_GUIDE.md - Re-run on `D:\workspace\novabase`

The [current reproduction commands](B1718_REPORT.md#reproduction) use the
planner and durability follow-up. Commands below reproduce the earlier audit.

> **Remediated build (2026-12-14):** the advice below to avoid 10K/100K/1M server loads is
> obsolete. The current WAL path loads 100K at ~5.7k docs/s and 1M over TCP is measured in
> `results/remediation/`. Commands for the new tests and benchmarks are in
> **REMEDIATION_REPORT.md** §7. Runtime Linux and power-loss probes remain blocked.

**Scope:** every result in this audit. Windows 10/11, PowerShell 7, ~10 GB free disk.
**Important:** this worktree ships `nova-server` (persistent database, mandatory auth). The old `nova serve`/`MemoryBackend` path does **not** exist here.

---

## 0. Environment

```powershell
cd D:\workspace\novabase
. .\audit\scripts\env.ps1      # GNU toolchain, MSYS2 PATH, D: target dir
```

`audit/scripts/env.ps1` sets:
```powershell
$env:CARGO_TARGET_DIR = 'D:\workspace\novabase\target-gnu-audit'
$env:PATH = 'C:\msys64\mingw64\bin;' + $env:PATH
$env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-gnu'
$env:NOVADB_AUDIT = 'D:\workspace\novabase\audit'
```

Python (for benchmark scripts) must be the full interpreter that has `psycopg/pymongo/redis/duckdb/numpy/psutil`:

```powershell
$py = (Get-Command python.exe).Source
```

---

## 1. Build and gates

```powershell
cargo +stable-x86_64-pc-windows-gnu fmt --all -- --check
cargo +stable-x86_64-pc-windows-gnu build --workspace --release
cargo +stable-x86_64-pc-windows-gnu test --workspace
cargo +stable-x86_64-pc-windows-gnu clippy --workspace --all-targets -- -D warnings   # expected FAIL: assert_is_empty

cd audit\harness
cargo +stable-x86_64-pc-windows-gnu build --release
cd ..\..
```

Expected: fmt pass, build pass, tests **137 pass**, clippy **6 errors**.

---

## 2. NovaDB server (1K run, the only feasible size)

```powershell
$token = "0123456789abcdef" * 4
$env:NOVADB_ADMIN_TOKEN = $token
$env:NOVADB_TOKEN = $token

Remove-Item audit\tmp\nova1k -Recurse -Force -ErrorAction SilentlyContinue
$p = Start-Process target-gnu-audit\release\nova-server.exe `
  -ArgumentList "--listen","127.0.0.1:57620","--data-dir","audit\tmp\nova1k" `
  -PassThru -WindowStyle Hidden `
  -RedirectStandardOutput audit\logs\nova1k.out -RedirectStandardError audit\logs\nova1k.err
Start-Sleep 3

& target-gnu-audit\release\bench_server.exe 127.0.0.1:57620 1000 16 |
  Tee-Object audit\results\competitive\novadb-server-1000.jsonl

Stop-Process -Id $p.Id
```

Expected (~170 s):

```
load_rate 5.9 docs/s, load_failures 237/1000,
point p50 10.6 ms, update p50 503.7 ms, delete p50 565.7 ms,
concurrency 98/356/654/905 QPS at 1/4/8/16 threads
```

`bench_server` reads `NOVADB_TOKEN` and attaches it to every request. Without it, all statements return `Authentication` errors.

### 2.1 Retry the failed aggregate query (shows it was a timeout)

```powershell
$p = Start-Process target-gnu-audit\release\nova-server.exe `
  -ArgumentList "--listen","127.0.0.1:57621","--data-dir","audit\tmp\nova1k" -PassThru -WindowStyle Hidden
Start-Sleep 2
& target-gnu-audit\release\nova.exe --address 127.0.0.1:57621 --token $token query ":collections"
& target-gnu-audit\release\nova.exe --address 127.0.0.1:57621 --token $token query "bench.get { score == 42 } | limit 5"
Stop-Process -Id $p.Id
```

Expected: `bench  945` and a non-empty `Documents([...score: Int64(42)...])` in ~50 ms.

**Do not attempt 10K/100K/1M server loads.** The write path is O(n) per statement (see §3); a 10K load is quadratic and takes days.

---

## 3. Persistence cost, correctness, crash, lock

```powershell
$b = "target-gnu-audit\release"
New-Item -ItemType Directory -Force audit\tmp\persist\p100,audit\tmp\persist\p1000,audit\tmp\persist\p10000 | Out-Null

# per-statement write cost
& "$b\persist_probe.exe" snapshot audit\tmp\persist\p100\database.pages 100
& "$b\persist_probe.exe" open     audit\tmp\persist\p100
& "$b\persist_probe.exe" snapshot audit\tmp\persist\p1000\database.pages 1000
& "$b\persist_probe.exe" open     audit\tmp\persist\p1000
& "$b\persist_probe.exe" snapshot audit\tmp\persist\p10000\database.pages 10000
& "$b\persist_probe.exe" open     audit\tmp\persist\p10000

# executor correctness at scale
& "$b\persist_probe.exe" query 100000
& "$b\persist_probe.exe" query 1000000

# exclusive lock
& "$b\persist_probe.exe" lock audit\tmp\persist\p1000
```

Expected:

```
single_write_ms: 19.0  -> 601.9  -> 40908.6
query 100000: count=1000  expected=1000  match=true   (~130 ms)
query 1000000: count=10000 expected=10000 match=true (~1390 ms)
lock: first_ok=true second_ok=false (os error 33)
```

### 3.1 Crash during a commit

```powershell
Remove-Item audit\tmp\persist\crash -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force audit\tmp\persist\crash | Out-Null
& "$b\persist_probe.exe" snapshot audit\tmp\persist\crash\database.pages 200
$p = Start-Process "$b\persist_probe.exe" -ArgumentList "loop","audit\tmp\persist\crash" `
  -PassThru -WindowStyle Hidden -RedirectStandardOutput audit\logs\crash-loop.out
Start-Sleep -Milliseconds 2500
Stop-Process -Id $p.Id -Force
& "$b\persist_probe.exe" open audit\tmp\persist\crash
Get-ChildItem audit\tmp\persist\crash
```

Expected: 240 documents recovered (200 + 40 printed commits), no corruption, and a leftover `.tmpXXXXXX` file of 32,768 bytes.

### 3.2 Storage / index crash probes

```powershell
& "$b\storage_crash.exe" storage-write audit\tmp\sc.pages 400
& "$b\storage_crash.exe" storage-reopen audit\tmp\sc.pages      # 400 recovered
& "$b\storage_crash.exe" index-write audit\tmp\scidx 200
& "$b\storage_crash.exe" index-reopen audit\tmp\scidx           # indexes 1, data 0
& "$b\storage_crash.exe" index-recreate audit\tmp\scidx         # already exists
```

---

## 4. Semantics and atomicity

```powershell
& "$b\semantics.exe"  2>&1 | Tee-Object audit\results\semantics.jsonl
& "$b\atomicity.exe"  2>&1 | Tee-Object audit\results\atomicity.jsonl
& "$b\accept_mode.exe"
```

Expected: semantics 40/43 pass (3 failures: `contains-missing-field`, two `_id` cases); atomicity 5/5 cases confirm defects; accept probe prints `WouldBlock` os error 10035.

Note: `semantics.exe` prints a trailing `semantics cases complete; rows=0` line; `aggregate.py` skips non-JSON lines.

---

## 5. In-process microbenchmarks

```powershell
& "$b\bench_engine.exe"         | Tee-Object audit\results\engine-inprocess.json
& "$b\bench_engine.exe" storage | Tee-Object audit\results\engine-storage.json
```

Expected: memory insert 545K–887K/s, scan 0.68 ms→1,357 ms at 1K→1M, parse 517K/s, storage insert 1,420–2,218/s with per-100 cost growing 8→114 ms, indexed insert ~128–140/s.

---

## 6. Comparison engines

The 2026-12-13 results are reused because those engines and their data were not modified. To re-verify the host, run the SQLite control:

```powershell
& $py audit\bench\competitive.py --engine sqlite --size 100000 `
  --workdir audit\tmp\bench\sqlite-100000-control `
  --out audit\results\competitive\sqlite-100000-control.json
```

Expected: `status: ok`, 100K rows, `score42=1000`, load 0.2–0.3 s.

To re-run a full comparison engine, start the service first:

- **PostgreSQL** (`audit\tools\postgres\bin\bin\pg_ctl.exe`, port 55432, fast config in `audit\logs\pg.log`)
- **MongoDB** (`C:\Program Files\MongoDB\Server\9.0\bin\mongod.exe`, port 57017)
- **Redis** (`C:\Program Files\Redis\redis-server.exe`, port 57018)
- **DuckDB/SQLite**: no service.

Then:
```powershell
& $py audit\bench\competitive.py --engine <engine> --size <n> `
  --workdir "audit\tmp\bench\<engine>-<n>" `
  --out "audit\results\competitive\<engine>-<n>.json"
```

**Known blockers (do not report as passes):**
- PostgreSQL durable-config restart timed out → durability **blocked**.
- Redis durability run had `aof_enabled=0` → **invalid**.
- NovaDB 10K/100K/1M server runs → **blocked by design** (O(n) write).

---

## 7. Aggregate

```powershell
& $py audit\bench\aggregate.py
```

Outputs `audit/results/summary.json` and `summary.md` (tables used by `BENCHMARK_REPORT.md`). The aggregate reads `competitive/*.json`, `competitive/novadb-server-*.jsonl`, `engine-*.json`, `durability.json`, `durability-servers.json`, `durability-persistent.json`, `atomicity.jsonl`, `semantics.jsonl`.

---

## 8. Artifact checklist

```
audit/results/
├─ competitive/
│  ├─ {sqlite,postgres,mongo,redis,duckdb}-{1000,10000,100000,1000000}.json
│  ├─ sqlite-100000-control.json
│  └─ novadb-server-1000.jsonl
├─ engine-inprocess.json
├─ engine-storage.json
├─ durability.json
├─ durability-servers.json
├─ durability-persistent.json
├─ atomicity.jsonl
├─ semantics.jsonl
├─ summary.json
├─ summary.md
└─ previous-memorybackend/        # archived 2026-12-13 NovaDB MemoryBackend runs (not comparable)
```

---

## 9. Troubleshooting

| Symptom | Fix |
|---|---|
| `link.exe not found` | Use the GNU toolchain (`RUSTUP_TOOLCHAIN` in `env.ps1`) |
| `python` lacks duckdb | Use the absolute Python path (`$py`) |
| `nova-server` exits: `set NOVADB_ADMIN_TOKEN` | Export a 64-hex-digit token |
| Every query returns `Authentication` | Pass `--token` / set `NOVADB_TOKEN` |
| `cannot lock database directory` | Another `nova-server`/probe holds the dir; stop it |
| `pg_isready` missing | This PostgreSQL build ships `pg_ctl` only; use `pg_ctl status` |
| Port in use | `netstat -ano | findstr :576` |
| Clippy fails | Expected (`clippy::assert_is_empty`) |

---

*All raw data in `audit/results/`; all commands above were executed on 2026-12-14.*
