"""Aggregates every audit result file into one machine-readable summary plus
Markdown tables used by BENCHMARK_REPORT.md.

Nothing is invented here: missing values stay null and are rendered as `-`.
"""

import glob
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# Input result directory (defaults to results/) and output directory for the
# aggregate files. Passing a remediation directory lets the current evidence
# regenerate the top-level summary without destroying archived runs.
RES = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.join(ROOT, "results")
OUT = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else RES
ENGINES = ["novadb-server", "novadb-server-indexed", "sqlite", "postgres", "mongo", "redis", "duckdb"]
SIZES = [1000, 10000, 100000, 1000000]
METRICS = [
    ("load", "Load (s)"),
    ("index_build", "Index build (s)"),
    ("point", "Point read p50 (ms)"),
    ("index_equality", "Indexed equality p50 (ms)"),
    ("index_range", "Indexed range p50 (ms)"),
    ("scan", "Scan workload p50 (ms)"),
    ("update", "Update p50 (ms)"),
    ("delete", "Delete p50 (ms)"),
]


def load_json(path):
    with open(path, encoding="utf-8") as handle:
        return json.load(handle)


def engine_rows():
    rows = {}
    for path in sorted(glob.glob(os.path.join(RES, "competitive", "*.json"))):
        data = load_json(path)
        engine = data["engine"]
        if engine == "postgres":
            engine = "postgres"
        rows[(engine, data["size"])] = data
    # Remediation evidence keeps the competitor JSON next to the server JSONL
    # instead of in a `competitive/` subdirectory.
    for path in sorted(glob.glob(os.path.join(RES, "*.json"))):
        data = load_json(path)
        if not isinstance(data, dict):
            continue
        engine = data.get("engine")
        if engine in ENGINES and "size" in data:
            rows[(engine, data["size"])] = data
    for path in sorted(glob.glob(os.path.join(RES, "competitive", "novadb-server-*.jsonl"))) + sorted(
        glob.glob(os.path.join(RES, "novadb-server-*.jsonl"))
    ):
        for line in open(path, encoding="utf-8"):
            line = line.strip()
            if not line:
                continue
            data = json.loads(line)
            engine = "novadb-server-indexed" if data.get("indexed_fields") else "novadb-server"
            rss_mb = None
            memory_path = path[: -len(".jsonl")] + "-memory.json"
            if os.path.exists(memory_path):
                memory = load_json(memory_path)
                # The in-process sample uses `peak_sample_mib`; only the server
                # sampler records `peak_working_set_mib`.
                rss_mb = memory.get("peak_working_set_mib")
            rows[(engine, data["n"])] = {
                "engine": engine,
                "size": data["n"],
                "load": {"seconds": data["load_seconds"], "docs_per_second": data["load_rate"]},
                "index_build": (
                    {"seconds": data["index_build_seconds"]}
                    if data.get("index_build_seconds")
                    else None
                ),
                "point": data.get("point"),
                "index_equality": data.get("index_equality"),
                "index_range": data.get("index_range"),
                "scan": data.get("scan"),
                "update": data.get("update"),
                "delete": data.get("delete"),
                "concurrency": data.get("concurrency"),
                "correctness": {
                    "rows": None,
                    "score42": data.get("score_count"),
                    "expected_score42": data.get("score_expected"),
                    "match": data.get("score_match"),
                },
                "status": "ok" if data.get("load_failures", 0) == 0 else "partial",
                "load_failures": data.get("load_failures"),
                "rss_mb": rss_mb,
                "crud_errors": {
                    "update": (data.get("update") or {}).get("errors"),
                    "delete": (data.get("delete") or {}).get("errors"),
                },
                "error_samples": (data.get("load_error_samples") or [])[:3],
            }
    partial = os.path.join(ROOT, "tmp", "nova-50k.jsonl")
    if os.path.exists(partial):
        for line in open(partial, encoding="utf-8"):
            line = line.strip()
            if not line:
                continue
            data = json.loads(line)
            rows[("novadb-server", data["n"])] = {
                "engine": "novadb-server",
                "size": data["n"],
                "load": {"seconds": data["load_seconds"], "docs_per_second": data["load_rate"]},
                "index_build": None,
                "point": data.get("point"),
                "index_equality": data.get("index_equality"),
                "index_range": data.get("index_range"),
                "scan": data.get("scan"),
                "update": data.get("update"),
                "delete": data.get("delete"),
                "concurrency": data.get("concurrency"),
                "correctness": {
                    "rows": None,
                    "score42": data.get("score_count"),
                    "expected_score42": data.get("score_expected"),
                    "match": data.get("score_match"),
                },
                "status": "partial",
                "load_failures": data.get("load_failures"),
                "error_samples": (data.get("load_error_samples") or [])[:3],
            }
    return rows


def value(data, key, field="p50_ms"):
    section = data.get(key)
    if section is None:
        return None
    if field == "seconds":
        return section.get("seconds") if isinstance(section, dict) else None
    return section.get(field) if isinstance(section, dict) else None


def fmt(value_, digits=2):
    if value_ is None:
        return "-"
    if isinstance(value_, float):
        return f"{value_:.{digits}f}"
    return str(value_)


def json_lines(filename):
    path = os.path.join(RES, filename)
    if not os.path.exists(path):
        return []
    with open(path, encoding="utf-8-sig") as source:
        return [json.loads(line) for line in source if line.lstrip().startswith("{")]


def main():
    rows = engine_rows()
    summary = {
        "generated_from": os.path.relpath(RES, ROOT).replace("\\", "/") + "/*",
        "engines": ENGINES,
        "sizes": SIZES,
        "cells": {},
        "notes": {
            "novadb-server": "TCP workload without secondary indexes. The scan metric returns at most 20 matching documents.",
            "redis": "No native query language; ZSET indexes maintained manually by the harness.",
            "duckdb": "Embedded OLAP; single connection.",
            "novadb-server-indexed": "Same TCP workload with indexes on name, score and age created after load. See each run's report for plan selection.",
        },
    }
    for (engine, size), data in rows.items():
        summary["cells"].setdefault(engine, {})[str(size)] = {
            "status": data.get("status"),
            "load_seconds": value(data, "load", "seconds"),
            "load_failures": data.get("load_failures"),
            "index_build_seconds": value(data, "index_build", "seconds"),
            "p50": {key: value(data, key) for key, _ in METRICS},
            "p95": {key: value(data, key, "p95_ms") for key, _ in METRICS},
            "p99": {key: value(data, key, "p99_ms") for key, _ in METRICS},
            "concurrency": data.get("concurrency"),
            "crud_errors": data.get("crud_errors"),
            "rss_mb": data.get("rss_mb"),
            "disk_bytes": data.get("disk_bytes"),
            "correctness": data.get("correctness"),
            "error_samples": data.get("error_samples"),
        }

    engine_files = {}
    for name in ("engine-inprocess.json", "engine-storage.json"):
        path = os.path.join(RES, name)
        if os.path.exists(path):
            text = open(path, encoding="utf-8").read().strip()
            engine_files[name] = json.loads(text)

    summary["novadb_in_process"] = engine_files
    for name in ("durability.json", "durability-servers.json", "durability-persistent.json"):
        path = os.path.join(RES, name)
        if os.path.exists(path):
            summary[name.replace(".json", "")] = load_json(path)
    summary["atomicity"] = json_lines("atomicity.jsonl")
    summary["semantics"] = json_lines("semantics.jsonl")

    os.makedirs(OUT, exist_ok=True)

    # Each engine retains the original workload and durability configuration.
    lines = [
        "NovaDB's scan workload returns up to 20 documents. "
        "The SQL and MongoDB scan workloads count all matches.",
        "",
    ]

    with open(os.path.join(OUT, "summary.json"), "w", encoding="utf-8") as handle:
        json.dump(summary, handle, indent=2)

    # Markdown: one table per size, plus throughput table.
    for size in SIZES:
        lines.append(f"### {size:,} records\n")
        header = "| Engine | " + " | ".join(label for _, label in METRICS) + " | p95 point | RSS (MB) | Disk (MB) |"
        lines.append(header)
        lines.append("|" + "---|" * (len(METRICS) + 4))
        for engine in ENGINES:
            data = rows.get((engine, size))
            if not data:
                continue
            cells = []
            for key, _ in METRICS:
                cell = fmt(value(data, key, "seconds" if key in ("load", "index_build") else "p50_ms"), 3)
                if key in ("update", "delete"):
                    errors = (data.get(key) or {}).get("errors")
                    if errors:
                        cell = f"{cell} ({errors} err)"
                cells.append(cell)
            disk = data.get("disk_bytes")
            lines.append(
                f"| {engine} | " + " | ".join(cells) + f" | {fmt(value(data, 'point', 'p95_ms'), 3)} | {fmt(data.get('rss_mb'), 1)} | {fmt(disk / 1048576 if disk is not None else None, 1)} |"
            )
        lines.append("")

    lines.append("### Throughput (load) documents/second\n")
    lines.append("| Engine | 1K | 10K | 100K | 1M |")
    lines.append("|---|---|---|---|---|")
    for engine in ENGINES:
        row = [engine]
        for size in SIZES:
            data = rows.get((engine, size))
            seconds = value(data, "load", "seconds") if data else None
            if data and data.get("load", {}).get("docs_per_second"):
                row.append(fmt(data["load"]["docs_per_second"], 0))
            elif seconds:
                row.append(fmt(size / seconds, 0))
            else:
                row.append("-")
        lines.append("| " + " | ".join(row) + " |")

    lines.append("\n### Point-read QPS by client threads\n")
    lines.append("| Engine | Size | 1 | 4 | 8 | 16 |")
    lines.append("|---|---|---|---|---|---|")
    for engine in ENGINES:
        for size in SIZES:
            data = rows.get((engine, size))
            if not data or not data.get("concurrency"):
                continue
            by_thread = {item["threads"]: item for item in data["concurrency"]}
            if not by_thread:
                continue
            row = [engine, f"{size:,}"]
            for threads in (1, 4, 8, 16):
                probe = by_thread.get(threads)
                if probe is None:
                    row.append("-")
                    continue
                qps = fmt(probe["qps"], 0)
                errors = probe.get("errors")
                row.append(f"{qps} ({errors} err)" if errors else qps)
            lines.append("| " + " | ".join(row) + " |")

    markdown = "\n".join(lines)
    with open(os.path.join(OUT, "summary.md"), "w", encoding="utf-8") as handle:
        handle.write(markdown + "\n")
    print(markdown)


if __name__ == "__main__":
    main()
