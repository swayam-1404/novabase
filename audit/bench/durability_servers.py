"""Crash-recovery probes for the three server-class comparison databases.

A process crash is simulated by stopping the server in the harshest supported
way (PostgreSQL `-m immediate`, force-kill for MongoDB and Redis) or by
force-killing it, then restarting and counting the rows. Machine power loss is
still not simulated.
"""

import json
import os
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TMP = os.path.join(ROOT, "tmp")
PG_BIN = os.path.join(ROOT, "tools", "postgres", "bin", "bin")
PG_DATA = os.path.join(TMP, "pgdata")
PG_PORT = "55432"
MONGO_PORT = 57017
REDIS_PORT = 57018
RESULTS = os.path.join(ROOT, "results", "durability-servers.json")


def pg_start(durable=True):
    extra = "-c fsync=on -c synchronous_commit=on -c full_page_writes=on" if durable else ""
    return subprocess.run(
        [os.path.join(PG_BIN, "pg_ctl.exe"), "-D", PG_DATA, "-o", f"-p {PG_PORT} {extra}", "-l", os.path.join(ROOT, "logs", "pg-durable.log"), "-w", "start"],
        capture_output=True,
        text=True,
        timeout=120,
    )


def pg_stop(mode="fast"):
    return subprocess.run(
        [os.path.join(PG_BIN, "pg_ctl.exe"), "-D", PG_DATA, "-m", mode, "-w", "stop"],
        capture_output=True,
        text=True,
        timeout=120,
    )


def postgres_probe():
    import psycopg

    out = {}
    stop_existing = pg_stop("fast")
    out["stop_existing"] = (stop_existing.stdout + stop_existing.stderr).strip()[-200:]
    time.sleep(1)
    small = pg_start(durable=True)
    out["start"] = small.stdout.strip()[-200:]
    out["start_code"] = small.returncode
    if small.returncode != 0:
        out["error"] = small.stderr.strip()[-300:]
        return out
    conn = psycopg.connect(host="127.0.0.1", port=int(PG_PORT), user="postgres", dbname="postgres", autocommit=True)
    conn.execute("DROP TABLE IF EXISTS durable_bench")
    conn.execute("CREATE TABLE durable_bench (id BIGINT PRIMARY KEY, name TEXT)")
    with conn.cursor() as cur:
        cur.executemany("INSERT INTO durable_bench VALUES (%s, %s)", [(i, f"u{i}") for i in range(20000)])
    conn.commit()
    out["written"] = conn.execute("SELECT COUNT(*) FROM durable_bench").fetchone()[0]
    conn.close()
    stop = pg_stop("immediate")
    out["crash_stop"] = stop.stdout.strip()[-120:]
    restart = pg_start(durable=True)
    out["restart_code"] = restart.returncode
    out["restart"] = restart.stdout.strip()[-160:]
    if restart.returncode != 0:
        out["error"] = restart.stderr.strip()[-300:] + restart.stdout.strip()[-300:]
        return out
    conn = psycopg.connect(host="127.0.0.1", port=int(PG_PORT), user="postgres", dbname="postgres", autocommit=True)
    out["recovered"] = conn.execute("SELECT COUNT(*) FROM durable_bench").fetchone()[0]
    conn.close()
    pg_stop("fast")
    out["expected"] = 20000
    return out


def mongo_probe():
    from pymongo import MongoClient

    out = {}
    log = os.path.join(ROOT, "logs", "mongo-durable.log")
    def start():
        return subprocess.Popen(
            [
                r"C:\Program Files\MongoDB\Server\9.0\bin\mongod.exe",
                "--dbpath", os.path.join(TMP, "mongo"),
                "--port", str(MONGO_PORT),
                "--bind_ip", "127.0.0.1",
                "--logpath", log,
                "--logappend",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    proc = start()
    deadline = time.time() + 90
    client = None
    while time.time() < deadline:
        try:
            client = MongoClient(f"mongodb://127.0.0.1:{MONGO_PORT}", serverSelectionTimeoutMS=1000)
            client.admin.command("ping")
            break
        except Exception:
            time.sleep(0.5)
    if client is None:
        out["error"] = "mongod did not start"
        return out
    db = client.durable_probe
    db.bench.drop()
    db.bench.insert_many([{"_id": i, "name": f"u{i}"} for i in range(20000)], ordered=False)
    out["written"] = db.bench.count_documents({})
    client.close()
    proc.kill()
    proc.wait()
    time.sleep(1)
    proc = start()
    deadline = time.time() + 90
    client = None
    while time.time() < deadline:
        try:
            client = MongoClient(f"mongodb://127.0.0.1:{MONGO_PORT}", serverSelectionTimeoutMS=1000)
            client.admin.command("ping")
            break
        except Exception:
            time.sleep(0.5)
    if client is None:
        out["error"] = "mongod did not restart"
        return out
    out["recovered"] = client.durable_probe.bench.count_documents({})
    out["expected"] = 20000
    client.close()
    proc.kill()
    proc.wait()
    return out


def redis_probe():
    import redis

    out = {}
    directory = os.path.join(TMP, "redis-durable")
    shutil.rmtree(directory, ignore_errors=True)
    os.makedirs(directory, exist_ok=True)
    config = os.path.join(directory, "redis.conf")
    with open(config, "w", encoding="utf-8") as handle:
        handle.write(
            f"port {REDIS_PORT}\nbind 127.0.0.1\ndir {directory}\n"
            "appendonly yes\nappendfsync everysec\nsave \"\"\n"
        )
    def start():
        return subprocess.Popen(
            [r"C:\Program Files\Redis\redis-server.exe", config],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    proc = start()
    deadline = time.time() + 30
    client = None
    while time.time() < deadline:
        try:
            client = redis.Redis(host="127.0.0.1", port=REDIS_PORT, db=0, protocol=2, decode_responses=True)
            client.ping()
            break
        except Exception:
            time.sleep(0.3)
    if client is None:
        out["error"] = "redis did not start"
        return out
    pipe = client.pipeline(transaction=False)
    for i in range(20000):
        pipe.hmset(f"u{i}", {"name": f"u{i}", "score": i % 100})
        if i % 1000 == 999:
            pipe.execute()
    pipe.execute()
    out["written"] = client.dbsize()
    # Give everysec AOF one second to flush, then crash.
    time.sleep(1.2)
    client.close()
    proc.kill()
    proc.wait()
    time.sleep(0.5)
    proc = start()
    deadline = time.time() + 30
    client = None
    while time.time() < deadline:
        try:
            client = redis.Redis(host="127.0.0.1", port=REDIS_PORT, db=0, protocol=2, decode_responses=True)
            client.ping()
            break
        except Exception:
            time.sleep(0.3)
    if client is None:
        out["error"] = "redis did not restart"
        return out
    out["recovered"] = client.dbsize()
    out["expected"] = 20000
    info = client.info("persistence")
    out["aof_enabled"] = info.get("aof_enabled")
    client.close()
    proc.kill()
    proc.wait()
    return out


def main():
    results = {}
    for name, probe in (("postgresql", postgres_probe), ("mongodb", mongo_probe), ("redis_aof", redis_probe)):
        started = time.perf_counter()
        try:
            results[name] = probe()
            results[name]["status"] = "ok"
        except Exception as error:
            results[name] = {"status": "failed", "error": f"{type(error).__name__}: {error}"}
        results[name]["wall_seconds"] = round(time.perf_counter() - started, 2)
        print(name, json.dumps(results[name])[:400], flush=True)
        with open(RESULTS, "w", encoding="utf-8") as handle:
            json.dump(results, handle, indent=2)


if __name__ == "__main__":
    main()
