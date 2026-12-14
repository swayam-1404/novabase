"""Durability / crash-recovery probes.

Scope limit that is reported in BENCHMARK_REPORT.md: this only simulates a
*process* crash (os._exit / TerminateProcess). A machine crash or power loss
cannot be simulated on this host, so power-loss durability is inferred from
the configured flush policy, not measured.
"""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TMP = os.path.join(ROOT, "tmp", "durability")
RESULTS = os.path.join(ROOT, "results", "durability.json")
PYTHON = sys.executable
CHILD = os.path.join(ROOT, "bench", "durable_child.py")
STORAGE_CRASH = os.path.join(
    os.path.dirname(ROOT), "target-gnu-audit", "release", "storage_crash.exe"
)
NOVA = os.path.join(os.path.dirname(ROOT), "target-gnu-audit", "release", "nova.exe")


def child(engine, path, size, mode):
    started = time.perf_counter()
    completed = subprocess.run(
        [PYTHON, CHILD, engine, path, str(size), mode],
        capture_output=True,
        text=True,
        timeout=1800,
    )
    return {
        "exit_code": completed.returncode,
        "seconds": round(time.perf_counter() - started, 2),
        "stdout": completed.stdout.strip()[:200],
        "stderr": completed.stderr.strip()[-500:],
    }


def sqlite_probe(mode):
    path = os.path.join(TMP, f"sqlite-{mode}.db")
    out = {"path": path, "configured_synchronous": mode}
    out["child"] = child("sqlite", path, 20000, mode)
    conn = sqlite3.connect(path)
    out["recovered_rows"] = conn.execute("SELECT COUNT(*) FROM bench").fetchone()[0]
    out["integrity_check"] = conn.execute("PRAGMA integrity_check").fetchone()[0]
    out["expected_rows"] = 20000
    conn.close()
    out["journals_left"] = [name for name in os.listdir(TMP) if name.startswith(os.path.basename(path))]
    return out


def duckdb_probe():
    import duckdb

    path = os.path.join(TMP, "duckdb.db")
    out = {"path": path}
    out["child"] = child("duckdb", path, 20000, "default")
    try:
        conn = duckdb.connect(path)
        out["recovered_rows"] = conn.execute("SELECT COUNT(*) FROM bench").fetchone()[0]
        conn.close()
    except Exception as error:
        out["recovered_rows"] = None
        out["error"] = f"{type(error).__name__}: {error}"
    out["expected_rows"] = 20000
    return out


def storage_probe():
    out = {}
    crash_path = os.path.join(TMP, "storage-crash.pages")
    graceful_path = os.path.join(TMP, "storage-graceful.pages")
    for path in (crash_path, graceful_path):
        if os.path.exists(path):
            os.remove(path)
    run = subprocess.run([STORAGE_CRASH, "storage-write", crash_path, "400"], capture_output=True, text=True)
    out["crash_write"] = run.stdout.strip()
    out["crash_file_bytes"] = os.path.getsize(crash_path) if os.path.exists(crash_path) else None
    run = subprocess.run([STORAGE_CRASH, "storage-reopen", crash_path], capture_output=True, text=True)
    out["crash_reopen"] = run.stdout.strip()
    run = subprocess.run([STORAGE_CRASH, "storage-graceful", graceful_path, "400"], capture_output=True, text=True)
    out["graceful_write"] = run.stdout.strip()
    run = subprocess.run([STORAGE_CRASH, "storage-reopen", graceful_path], capture_output=True, text=True)
    out["graceful_reopen"] = run.stdout.strip()
    out["expected_rows"] = 400
    return out


def index_probe():
    directory = os.path.join(TMP, "index-divergence")
    shutil.rmtree(directory, ignore_errors=True)
    os.makedirs(directory, exist_ok=True)
    out = {"directory": directory}
    run = subprocess.run([STORAGE_CRASH, "index-write", directory, "200"], capture_output=True, text=True)
    out["write"] = run.stdout.strip()
    out["write_exit"] = run.returncode
    out["snapshot_files"] = sorted(os.listdir(directory))
    run = subprocess.run([STORAGE_CRASH, "index-reopen", directory], capture_output=True, text=True)
    out["reopen"] = run.stdout.strip()
    run = subprocess.run([STORAGE_CRASH, "index-recreate", directory], capture_output=True, text=True)
    out["recreate"] = run.stdout.strip()
    return out


def nova_server_probe():
    port = 57690
    def start():
        return subprocess.Popen(
            [NOVA, "--address", f"127.0.0.1:{port}", "serve"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    process = start()
    time.sleep(1.5)
    insert = subprocess.run(
        [os.path.join(os.path.dirname(ROOT), "target-gnu-audit", "release", "probe_server.exe"), f"127.0.0.1:{port}", "300", "4"],
        capture_output=True,
        text=True,
        timeout=300,
    )
    process.kill()
    process.wait()
    process = start()
    time.sleep(1.5)
    query = subprocess.run(
        [NOVA, "--address", f"127.0.0.1:{port}", "query", "bench.get {}"],
        capture_output=True,
        text=True,
        timeout=60,
    )
    process.kill()
    process.wait()
    return {
        "insert": insert.stdout.strip()[-300:],
        "restart_query_exit": query.returncode,
        "restart_query_stdout": query.stdout.strip()[:300],
        "restart_query_stderr": query.stderr.strip()[:300],
    }


def main():
    os.makedirs(TMP, exist_ok=True)
    results = {}
    probes = {
        "sqlite_wal_normal": lambda: sqlite_probe("NORMAL"),
        "sqlite_wal_full": lambda: sqlite_probe("FULL"),
        "duckdb": duckdb_probe,
        "novadb_server_memory": nova_server_probe,
        "novadb_storage_engine": storage_probe,
        "novadb_indexed_backend": index_probe,
    }
    for name, probe in probes.items():
        started = time.perf_counter()
        try:
            results[name] = probe()
            results[name]["status"] = "ok"
        except Exception as error:
            results[name] = {"status": "failed", "error": f"{type(error).__name__}: {error}"}
        results[name]["wall_seconds"] = round(time.perf_counter() - started, 2)
        print(name, json.dumps(results[name])[:500], flush=True)
        with open(RESULTS, "w", encoding="utf-8") as handle:
            json.dump(results, handle, indent=2)


if __name__ == "__main__":
    main()
