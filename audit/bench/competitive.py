"""Competitive benchmark workload for NovaDB audit.

Runs exactly one (engine, size, mode) combination per invocation and writes a
JSON result. All engines receive the same deterministic dataset and equivalent
operations. Embedded engines are measured in-process; client/server engines
talk to isolated instances started by the orchestrator.

Not supported operations are recorded as null + `notes`, never invented.
"""

import argparse
import json
import os
import random
import sqlite3
import statistics
import sys
import threading
import time

CITIES = ["Pune", "Delhi", "Mumbai", "Kolkata", "Chennai", "Jaipur", "Patna", "Bhopal", "Surat", "Indore"]


def doc(i):
    return (
        i,
        f"u{i}",
        18 + (i * 7) % 60,
        (i * 37) % 100,
        i % 3 == 0,
        CITIES[i % 10],
    )


def expected_score42(n):
    return sum(1 for i in range(n) if (i * 37) % 100 == 42)


def expected_age_range(n):
    return sum(1 for i in range(n) if 30 <= 18 + (i * 7) % 60 <= 40)


def expected_active(n):
    return sum(1 for i in range(n) if i % 3 == 0)


def pct(values, p):
    if not values:
        return None
    values = sorted(values)
    index = min(len(values) - 1, max(0, int(round((p / 100.0) * (len(values) - 1)))))
    return values[index]


def summarize_ms(ns_values):
    if not ns_values:
        return {"count": 0, "p50_ms": None, "p95_ms": None, "p99_ms": None, "mean_ms": None}
    ms = [value / 1e6 for value in ns_values]
    return {
        "count": len(ms),
        "p50_ms": round(pct(ms, 50), 3),
        "p95_ms": round(pct(ms, 95), 3),
        "p99_ms": round(pct(ms, 99), 3),
        "mean_ms": round(statistics.fmean(ms), 3),
    }


def timed(fn, count, warmup=5):
    for _ in range(warmup):
        fn()
    samples = []
    errors = 0
    for _ in range(count):
        started = time.perf_counter_ns()
        try:
            fn()
        except Exception:
            errors += 1
        samples.append(time.perf_counter_ns() - started)
    summary = summarize_ms(samples)
    summary["errors"] = errors
    return summary


class MemorySampler(threading.Thread):
    def __init__(self, pid=None):
        super().__init__(daemon=True)
        self.pid = pid
        self.peak = 0
        self.cpu = 0.0
        self.stop_event = threading.Event()

    def run(self):
        try:
            import psutil

            proc = psutil.Process(self.pid) if self.pid else psutil.Process()
            while not self.stop_event.is_set():
                try:
                    self.peak = max(self.peak, proc.memory_info().rss)
                    self.cpu = sum(proc.cpu_times()[:2])
                except Exception:
                    pass
                self.stop_event.wait(0.1)
        except Exception:
            pass

    def stop(self):
        self.stop_event.set()
        self.join(timeout=2)


def base_notes(engine):
    notes = []
    if engine == "redis":
        notes.append("Redis has no native secondary indexes or query language; ZSETs were maintained manually as an index.")
    if engine == "duckdb":
        notes.append("DuckDB is an embedded OLAP engine; single-row transactional CRUD is not its target workload.")
    if engine == "nova":
        notes.append("NovaDB server uses MemoryBackend: data is never persisted and is lost on shutdown.")
    return notes


def run_sqlite(args, result):
    import psutil

    path = os.path.join(args.workdir, "bench.sqlite")
    if os.path.exists(path):
        os.remove(path)
    if os.path.exists(path + "-wal"):
        os.remove(path + "-wal")
    sync = "FULL" if args.mode == "durable" else "NORMAL"
    conn = sqlite3.connect(path, timeout=60, isolation_level=None)
    conn.execute(f"PRAGMA journal_mode=WAL")
    conn.execute(f"PRAGMA synchronous={sync}")
    conn.execute("PRAGMA cache_size=-262144")
    conn.execute("PRAGMA temp_store=MEMORY")
    conn.execute("CREATE TABLE bench (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, age INTEGER, score INTEGER, active INTEGER, city TEXT)")
    batch = []
    started = time.perf_counter()
    for i in range(args.size):
        batch.append(doc(i))
        if len(batch) == 1000:
            conn.execute("BEGIN")
            conn.executemany("INSERT INTO bench VALUES (?,?,?,?,?,?)", batch)
            conn.execute("COMMIT")
            batch = []
    if batch:
        conn.execute("BEGIN")
        conn.executemany("INSERT INTO bench VALUES (?,?,?,?,?,?)", batch)
        conn.execute("COMMIT")
    result["load"] = {"seconds": round(time.perf_counter() - started, 3)}
    started = time.perf_counter()
    conn.execute("CREATE INDEX idx_score ON bench(score)")
    conn.execute("CREATE INDEX idx_age ON bench(age)")
    result["index_build"] = {"seconds": round(time.perf_counter() - started, 3)}
    result["correctness"] = {"rows": conn.execute("SELECT COUNT(*) FROM bench").fetchone()[0]}
    result["correctness"]["score42"] = conn.execute("SELECT COUNT(*) FROM bench WHERE score=42").fetchone()[0]
    result["correctness"]["age_range"] = conn.execute("SELECT COUNT(*) FROM bench WHERE age BETWEEN 30 AND 40").fetchone()[0]
    result["correctness"]["active"] = conn.execute("SELECT COUNT(*) FROM bench WHERE active=1").fetchone()[0]
    result["disk_bytes"] = sum(os.path.getsize(path + suffix) for suffix in ("", "-wal", "-shm") if os.path.exists(path + suffix))
    rng = random.Random(42)
    names = [f"u{rng.randrange(args.size)}" for _ in range(400)]
    ops = 200 if args.size <= 1000 else (300 if args.size <= 100000 else 100)

    def point(name=names[0]):
        row = conn.execute("SELECT name FROM bench WHERE name=? LIMIT 1", (name,)).fetchone()
        assert row is not None and row[0] == name

    result["point"] = timed(lambda: point(names[rng.randrange(len(names))]), ops)
    result["index_equality"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE score=42 LIMIT 20").fetchall(), ops)
    result["index_range"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE age BETWEEN 30 AND 40 LIMIT 20").fetchall(), ops)
    result["scan"] = timed(lambda: conn.execute("SELECT COUNT(*) FROM bench WHERE active=1").fetchone(), 20 if args.size >= 1000000 else 50)
    update_names = [f"u{rng.randrange(args.size)}" for _ in range(ops // 2)]
    result["update"] = timed(lambda: conn.execute("UPDATE bench SET score=score+1 WHERE name=?", (update_names[rng.randrange(len(update_names))],)).rowcount, ops // 2)
    delete_names = [f"u{rng.randrange(args.size)}" for _ in range(ops // 2)]
    result["delete"] = timed(lambda: conn.execute("DELETE FROM bench WHERE name=?", (delete_names[rng.randrange(len(delete_names))],)).rowcount, ops // 2)
    conn.close()

    def threaded(thread_count, seconds=2.0):
        stop = time.time() + seconds
        counter = [0] * thread_count
        errors = [0] * thread_count

        def worker(index):
            c = sqlite3.connect(path, timeout=60, isolation_level=None, check_same_thread=False)
            c.execute("PRAGMA query_only=ON")
            while time.time() < stop:
                name = names[rng.randrange(len(names))]
                try:
                    c.execute("SELECT name FROM bench WHERE name=? LIMIT 1", (name,)).fetchone()
                    counter[index] += 1
                except Exception:
                    errors[index] += 1
            c.close()

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
        started = time.perf_counter()
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        return {"threads": thread_count, "qps": round(sum(counter) / (time.perf_counter() - started), 1), "errors": sum(errors)}

    result["concurrency"] = [threaded(t) for t in (1, 4, 8)]


def run_duckdb(args, result):
    import duckdb

    path = os.path.join(args.workdir, "bench.duckdb")
    for suffix in ("", ".wal"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    conn = duckdb.connect(path)
    conn.execute("CREATE TABLE bench (id BIGINT, name VARCHAR, age BIGINT, score BIGINT, active BOOLEAN, city VARCHAR)")
    csv_path = os.path.join(args.workdir, "bench.csv")
    import csv

    with open(csv_path, "w", newline="", encoding="utf-8") as handle:
        writer = csv.writer(handle)
        for i in range(args.size):
            writer.writerow(doc(i))
    started = time.perf_counter()
    conn.execute(f"COPY bench FROM '{csv_path}' (FORMAT CSV)")
    result["load"] = {"seconds": round(time.perf_counter() - started, 3), "method": "CSV COPY (native bulk load)"}
    os.remove(csv_path)
    started = time.perf_counter()
    conn.execute("CREATE INDEX idx_name ON bench(name)")
    conn.execute("CREATE INDEX idx_score ON bench(score)")
    conn.execute("CREATE INDEX idx_age ON bench(age)")
    conn.execute("CHECKPOINT")
    result["index_build"] = {"seconds": round(time.perf_counter() - started, 3)}
    result["correctness"] = {
        "rows": conn.execute("SELECT COUNT(*) FROM bench").fetchone()[0],
        "score42": conn.execute("SELECT COUNT(*) FROM bench WHERE score=42").fetchone()[0],
        "age_range": conn.execute("SELECT COUNT(*) FROM bench WHERE age BETWEEN 30 AND 40").fetchone()[0],
        "active": conn.execute("SELECT COUNT(*) FROM bench WHERE active").fetchone()[0],
    }
    result["disk_bytes"] = os.path.getsize(path) if os.path.exists(path) else 0
    rng = random.Random(42)
    names = [f"u{rng.randrange(args.size)}" for _ in range(400)]
    ops = 100 if args.size <= 1000 else (200 if args.size <= 100000 else 50)

    def point(name=names[0]):
        row = conn.execute("SELECT name FROM bench WHERE name=? LIMIT 1", (name,)).fetchone()
        assert row is not None and row[0] == name

    result["point"] = timed(lambda: point(names[rng.randrange(len(names))]), ops)
    result["index_equality"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE score=42 LIMIT 20").fetchall(), ops)
    result["index_range"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE age BETWEEN 30 AND 40 LIMIT 20").fetchall(), ops)
    result["scan"] = timed(lambda: conn.execute("SELECT COUNT(*) FROM bench WHERE active").fetchone(), 20)
    update_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["update"] = timed(lambda: conn.execute("UPDATE bench SET score=score+1 WHERE name=?", (update_names[rng.randrange(len(update_names))],)), ops // 2)
    delete_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["delete"] = timed(lambda: conn.execute("DELETE FROM bench WHERE name=?", (delete_names[rng.randrange(len(delete_names))],)), ops // 2)
    result["concurrency"] = None
    result["notes"].append("Concurrency not measured: a single DuckDB connection serializes within the process.")
    conn.close()


def run_postgres(args, result):
    import psycopg

    conn = psycopg.connect(host="127.0.0.1", port=args.port or 55432, user="postgres", dbname="postgres", autocommit=False)
    conn.execute("SET synchronous_commit = " + ("on" if args.mode == "durable" else "off"))
    conn.execute("DROP TABLE IF EXISTS bench")
    conn.execute("CREATE TABLE bench (id BIGINT PRIMARY KEY, name TEXT UNIQUE NOT NULL, age BIGINT, score BIGINT, active BOOLEAN, city TEXT)")
    conn.commit()
    started = time.perf_counter()
    batch = []
    with conn.cursor() as cur:
        for i in range(args.size):
            batch.append(doc(i))
            if len(batch) == 1000:
                cur.executemany("INSERT INTO bench VALUES (%s,%s,%s,%s,%s,%s)", batch)
                conn.commit()
                batch = []
        if batch:
            cur.executemany("INSERT INTO bench VALUES (%s,%s,%s,%s,%s,%s)", batch)
            conn.commit()
    result["load"] = {"seconds": round(time.perf_counter() - started, 3)}
    started = time.perf_counter()
    conn.execute("CREATE INDEX idx_score ON bench(score)")
    conn.execute("CREATE INDEX idx_age ON bench(age)")
    conn.execute("ANALYZE bench")
    conn.commit()
    result["index_build"] = {"seconds": round(time.perf_counter() - started, 3)}
    result["correctness"] = {
        "rows": conn.execute("SELECT COUNT(*) FROM bench").fetchone()[0],
        "score42": conn.execute("SELECT COUNT(*) FROM bench WHERE score=42").fetchone()[0],
        "age_range": conn.execute("SELECT COUNT(*) FROM bench WHERE age BETWEEN 30 AND 40").fetchone()[0],
        "active": conn.execute("SELECT COUNT(*) FROM bench WHERE active").fetchone()[0],
    }
    result["disk_bytes"] = conn.execute("SELECT pg_database_size('postgres')").fetchone()[0]
    rng = random.Random(42)
    names = [f"u{rng.randrange(args.size)}" for _ in range(400)]
    ops = 200 if args.size <= 1000 else (300 if args.size <= 100000 else 100)

    def point(name):
        row = conn.execute("SELECT name FROM bench WHERE name=%s LIMIT 1", (name,)).fetchone()
        assert row is not None and row[0] == name

    result["point"] = timed(lambda: point(names[rng.randrange(len(names))]), ops)
    result["index_equality"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE score=42 LIMIT 20").fetchall(), ops)
    result["index_range"] = timed(lambda: conn.execute("SELECT * FROM bench WHERE age BETWEEN 30 AND 40 LIMIT 20").fetchall(), ops)
    result["scan"] = timed(lambda: conn.execute("SELECT COUNT(*) FROM bench WHERE active").fetchone(), 20)
    update_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["update"] = timed(lambda: conn.execute("UPDATE bench SET score=score+1 WHERE name=%s", (update_names[rng.randrange(len(update_names))],)).rowcount, ops // 2)
    conn.commit()
    delete_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["delete"] = timed(lambda: conn.execute("DELETE FROM bench WHERE name=%s", (delete_names[rng.randrange(len(delete_names))],)).rowcount, ops // 2)
    conn.commit()
    conn.close()

    def threaded(thread_count, seconds=2.0):
        stop = time.time() + seconds
        counter = [0] * thread_count
        errors = [0] * thread_count

        def worker(index):
            c = psycopg.connect(host="127.0.0.1", port=args.port or 55432, user="postgres", dbname="postgres", autocommit=True)
            while time.time() < stop:
                name = names[rng.randrange(len(names))]
                try:
                    c.execute("SELECT name FROM bench WHERE name=%s LIMIT 1", (name,)).fetchone()
                    counter[index] += 1
                except Exception:
                    errors[index] += 1
            c.close()

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
        started = time.perf_counter()
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        return {"threads": thread_count, "qps": round(sum(counter) / (time.perf_counter() - started), 1), "errors": sum(errors)}

    result["concurrency"] = [threaded(t) for t in (1, 4, 8)]


def run_mongo(args, result):
    from pymongo import MongoClient, ASCENDING
    from pymongo.write_concern import WriteConcern

    client = MongoClient(f"mongodb://127.0.0.1:{args.port or 57017}", serverSelectionTimeoutMS=10000)
    db = client.novabench
    db.bench.drop()
    collection = db.get_collection("bench", write_concern=WriteConcern(w=1, j=args.mode == "durable"))
    started = time.perf_counter()
    batch = []
    for i in range(args.size):
        ident, name, age, score, active, city = doc(i)
        batch.append({"_id": ident, "name": name, "age": age, "score": score, "active": active, "city": city})
        if len(batch) == 1000:
            collection.insert_many(batch, ordered=False)
            batch = []
    if batch:
        collection.insert_many(batch, ordered=False)
    result["load"] = {"seconds": round(time.perf_counter() - started, 3)}
    started = time.perf_counter()
    collection.create_index([("name", ASCENDING)], unique=True)
    collection.create_index([("score", ASCENDING)])
    collection.create_index([("age", ASCENDING)])
    result["index_build"] = {"seconds": round(time.perf_counter() - started, 3)}
    result["correctness"] = {
        "rows": collection.count_documents({}),
        "score42": collection.count_documents({"score": 42}),
        "age_range": collection.count_documents({"age": {"$gte": 30, "$lte": 40}}),
        "active": collection.count_documents({"active": True}),
    }
    stats = db.command("collStats", "bench")
    result["disk_bytes"] = stats.get("storageSize", 0)
    result["logical_bytes"] = stats.get("size", 0)
    result["mem_mb"] = round(db.command("serverStatus")["mem"]["resident"], 1)
    rng = random.Random(42)
    names = [f"u{rng.randrange(args.size)}" for _ in range(400)]
    ops = 200 if args.size <= 1000 else (300 if args.size <= 100000 else 100)

    def point(name):
        row = collection.find_one({"name": name}, {"name": 1})
        assert row is not None and row["name"] == name

    result["point"] = timed(lambda: point(names[rng.randrange(len(names))]), ops)
    result["index_equality"] = timed(lambda: list(collection.find({"score": 42}).limit(20)), ops)
    result["index_range"] = timed(lambda: list(collection.find({"age": {"$gte": 30, "$lte": 40}}).limit(20)), ops)
    result["scan"] = timed(lambda: collection.count_documents({"active": True}), 20)
    update_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["update"] = timed(lambda: collection.update_one({"name": update_names[rng.randrange(len(update_names))]}, {"$inc": {"score": 1}}).modified_count, ops // 2)
    delete_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    result["delete"] = timed(lambda: collection.delete_one({"name": delete_names[rng.randrange(len(delete_names))]}).deleted_count, ops // 2)
    client.close()

    def threaded(thread_count, seconds=2.0):
        stop = time.time() + seconds
        counter = [0] * thread_count
        errors = [0] * thread_count
        local = MongoClient(f"mongodb://127.0.0.1:{args.port or 57017}", serverSelectionTimeoutMS=10000)
        coll = local.novabench.bench

        def worker(index):
            while time.time() < stop:
                name = names[rng.randrange(len(names))]
                try:
                    coll.find_one({"name": name}, {"name": 1})
                    counter[index] += 1
                except Exception:
                    errors[index] += 1

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
        started = time.perf_counter()
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        local.close()
        return {"threads": thread_count, "qps": round(sum(counter) / (time.perf_counter() - started), 1), "errors": sum(errors)}

    result["concurrency"] = [threaded(t) for t in (1, 4, 8)]


def run_redis(args, result):
    import redis

    client = redis.Redis(host="127.0.0.1", port=args.port or 57018, db=0, protocol=2, decode_responses=True)
    client.flushdb()
    started = time.perf_counter()
    pipe = client.pipeline(transaction=False)
    pending = 0
    for i in range(args.size):
        ident, name, age, score, active, city = doc(i)
        key = f"user:{name}"
        pipe.hmset(key, {"id": ident, "name": name, "age": age, "score": score, "active": int(active), "city": city})
        pipe.zadd("idx:score", {name: score})
        pipe.zadd("idx:age", {name: age})
        pending += 3
        if pending >= 3000:
            pipe.execute()
            pending = 0
    if pending:
        pipe.execute()
    result["load"] = {"seconds": round(time.perf_counter() - started, 3)}
    result["index_build"] = {"seconds": 0.0, "notes": "manual ZSET indexes maintained during load"}
    result["correctness"] = {
        "rows": client.zcard("idx:age"),
        "score42": client.zcount("idx:score", 42, 42),
        "age_range": client.zcount("idx:age", 30, 40),
        "active": None,
    }
    info = client.info("memory")
    result["mem_mb"] = round(info["used_memory"] / (1024 * 1024), 1)
    result["disk_bytes"] = 0
    rng = random.Random(42)
    names = [f"u{rng.randrange(args.size)}" for _ in range(400)]
    ops = 200 if args.size <= 1000 else (300 if args.size <= 100000 else 100)

    def point(name):
        row = client.hgetall(f"user:{name}")
        assert row and row["name"] == name

    def indexed(lo, hi):
        ids = client.zrangebyscore("idx:score" if lo == hi else "idx:age", lo, hi, start=0, num=20)
        if ids:
            pipe = client.pipeline(transaction=False)
            for name in ids:
                pipe.hgetall(f"user:{name}")
            pipe.execute()

    result["point"] = timed(lambda: point(names[rng.randrange(len(names))]), ops)
    result["index_equality"] = timed(lambda: indexed(42, 42), ops)
    result["index_range"] = timed(lambda: indexed(30, 40), ops)
    result["scan"] = None
    update_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    def update(name):
        old = int(client.hget(f"user:{name}", "score"))
        client.hset(f"user:{name}", "score", old + 1)
        client.zadd("idx:score", {name: old + 1})
    result["update"] = timed(lambda: update(update_names[rng.randrange(len(update_names))]), ops // 2)
    delete_names = [f"u{rng.randrange(args.size)}" for _ in range(ops)]
    def delete(name):
        client.delete(f"user:{name}")
        client.zrem("idx:score", name)
        client.zrem("idx:age", name)
    result["delete"] = timed(lambda: delete(delete_names[rng.randrange(len(delete_names))]), ops // 2)
    result["notes"].append("Full-scan aggregate is unsupported by Redis; no equivalent query was run.")
    client.close()

    def threaded(thread_count, seconds=2.0):
        stop = time.time() + seconds
        counter = [0] * thread_count
        errors = [0] * thread_count
        local = redis.Redis(host="127.0.0.1", port=args.port or 57018, db=0, protocol=2, decode_responses=True)

        def worker(index):
            while time.time() < stop:
                name = names[rng.randrange(len(names))]
                try:
                    local.hgetall(f"user:{name}")
                    counter[index] += 1
                except Exception:
                    errors[index] += 1

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
        started = time.perf_counter()
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        local.close()
        return {"threads": thread_count, "qps": round(sum(counter) / (time.perf_counter() - started), 1), "errors": sum(errors)}

    result["concurrency"] = [threaded(t) for t in (1, 4, 8)]


RUNNERS = {
    "sqlite": run_sqlite,
    "duckdb": run_duckdb,
    "postgres": run_postgres,
    "mongo": run_mongo,
    "redis": run_redis,
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--engine", required=True, choices=sorted(RUNNERS))
    parser.add_argument("--size", type=int, required=True)
    parser.add_argument("--mode", choices=["fast", "durable"], default="fast")
    parser.add_argument("--workdir", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--port", type=int)
    parser.add_argument("--server-pid", type=int)
    args = parser.parse_args()
    os.makedirs(args.workdir, exist_ok=True)
    result = {
        "engine": args.engine,
        "size": args.size,
        "mode": args.mode,
        "notes": base_notes(args.engine),
        "expected": {
            "score42": expected_score42(args.size),
            "age_range": expected_age_range(args.size),
            "active": expected_active(args.size),
        },
        "version": {
            "sqlite": lambda: sqlite3.sqlite_version,
        }.get(args.engine, lambda: None)(),
    }
    sampler = MemorySampler(args.server_pid)
    sampler.start()
    started = time.perf_counter()
    try:
        RUNNERS[args.engine](args, result)
        result["status"] = "ok"
    except Exception as error:
        result["status"] = "failed"
        result["error"] = f"{type(error).__name__}: {error}"
    finally:
        sampler.stop()
        result["wall_seconds"] = round(time.perf_counter() - started, 3)
        result["rss_mb"] = round(sampler.peak / (1024 * 1024), 1) if sampler.peak else None
        result["cpu_seconds"] = round(sampler.cpu, 2)
        os.makedirs(os.path.dirname(args.out), exist_ok=True)
        with open(args.out, "w", encoding="utf-8") as handle:
            json.dump(result, handle, indent=2, default=str)
        print(json.dumps({"engine": args.engine, "size": args.size, "status": result["status"]}))


if __name__ == "__main__":
    main()
