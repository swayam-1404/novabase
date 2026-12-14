"""Child process used by `durability.py` to simulate an abrupt crash.

Writes are committed (or flushed) and then the process terminates with
``os._exit`` so no destructor, close hook or checkpoint runs.
"""

import os
import sys

CITIES = ["Pune", "Delhi", "Mumbai", "Kolkata", "Chennai", "Jaipur", "Patna", "Bhopal", "Surat", "Indore"]


def row(i):
    return (i, f"u{i}", 18 + (i * 7) % 60, (i * 37) % 100, 1 if i % 3 == 0 else 0, CITIES[i % 10])


def main():
    engine, path, size, mode = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
    if engine == "sqlite":
        import sqlite3

        if os.path.exists(path):
            os.remove(path)
        for suffix in ("-wal", "-shm"):
            if os.path.exists(path + suffix):
                os.remove(path + suffix)
        conn = sqlite3.connect(path, isolation_level=None)
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute(f"PRAGMA synchronous={mode}")
        conn.execute("CREATE TABLE bench (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, score INTEGER, active INTEGER, city TEXT)")
        conn.execute("BEGIN")
        conn.executemany("INSERT INTO bench VALUES (?,?,?,?,?,?)", [row(i) for i in range(size)])
        conn.execute("COMMIT")
        sys.stdout.write("committed\n")
        sys.stdout.flush()
        os._exit(0)
    if engine == "duckdb":
        import duckdb

        for suffix in ("", ".wal"):
            if os.path.exists(path + suffix):
                os.remove(path + suffix)
        conn = duckdb.connect(path)
        conn.execute("CREATE TABLE bench (id BIGINT, name VARCHAR, age BIGINT, score BIGINT, active BIGINT, city VARCHAR)")
        conn.execute("BEGIN")
        conn.executemany("INSERT INTO bench VALUES (?,?,?,?,?,?)", [row(i) for i in range(size)])
        conn.execute("COMMIT")
        sys.stdout.write("committed\n")
        sys.stdout.flush()
        os._exit(0)
    raise SystemExit(f"unknown engine {engine}")


if __name__ == "__main__":
    main()
