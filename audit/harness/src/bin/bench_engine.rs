//! In-process microbenchmarks for NovaDB's own engines.
//!
//! The TCP server can only be loaded through one-connection-per-query and a
//! single global backend mutex, so these measurements separate engine cost from
//! transport cost. Every number is printed as JSON for `aggregate.py`.

use std::time::Instant;

use nova_core::document::Document;
use nova_core::nova_value::NovaValue;
use nova_executor::{execute, ExecutionBackend, IndexedBackend, MemoryBackend};
use nova_storage::StorageEngine;

fn document(i: usize) -> Document {
    let mut doc = Document::generated().expect("id");
    doc.insert("name", NovaValue::String(format!("u{i}")));
    doc.insert("age", NovaValue::Int64((18 + (i * 7) % 60) as i64));
    doc.insert("score", NovaValue::Int64(((i * 37) % 100) as i64));
    doc.insert("active", NovaValue::Boolean(i.is_multiple_of(3)));
    doc.insert("city", NovaValue::String("Pune".to_owned()));
    doc
}

fn run_query(backend: &mut impl ExecutionBackend, query: &str) -> (f64, usize, String) {
    let started = Instant::now();
    let parsed = nova_query::parse(query).expect("parse");
    let result = execute(&parsed, backend);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok(value) => {
            let text = format!("{value:?}");
            let docs = text.matches("NovaId(nova_").count();
            (ms, docs, text.chars().take(60).collect())
        }
        Err(error) => (ms, 0, format!("ERR {error}")),
    }
}

fn main() {
    let note = std::env::args().nth(1).unwrap_or_default();
    let storage_only = note == "storage";
    println!("{{\"engine\":\"novadb-in-process\",\"note\":\"{note}\"");

    // 1. MemoryBackend insert throughput.
    for n in [1_000usize, 10_000, 100_000, 1_000_000] {
        if storage_only {
            break;
        }
        let docs: Vec<Document> = (0..n).map(document).collect();
        let mut backend = MemoryBackend::new();
        backend.create_collection("bench").unwrap();
        let started = Instant::now();
        for doc in &docs {
            backend.insert("bench", doc.clone()).unwrap();
        }
        let seconds = started.elapsed().as_secs_f64();
        println!(
            ",\"memory_insert_{n}\":{{\"documents\":{n},\"seconds\":{seconds:.3},\"docs_per_second\":{:.0}}}",
            n as f64 / seconds
        );
        drop(docs);
        drop(backend);
    }

    // 2. Full-scan query latency on MemoryBackend (no index support at all).
    for n in [1_000usize, 10_000, 100_000, 1_000_000] {
        if storage_only {
            break;
        }
        let mut backend = MemoryBackend::new();
        backend.create_collection("bench").unwrap();
        for i in 0..n {
            backend.insert("bench", document(i)).unwrap();
        }
        let _ = run_query(&mut backend, "bench.get { score == 42 } | limit 20");
        let mut times = Vec::new();
        for _ in 0..5 {
            let (ms, _, _) = run_query(&mut backend, "bench.get { score == 42 } | limit 20");
            times.push(ms);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let (count_ms, docs, sample) =
            run_query(&mut backend, "bench.get { score == 42 } | limit 20");
        let expected = (0..n).filter(|i| (i * 37) % 100 == 42).count();
        println!(
            ",\"memory_scan_{n}\":{{\"p50_ms\":{:.3},\"min_ms\":{:.3},\"max_ms\":{:.3},\"last_ms\":{count_ms:.3},\"returned\":{docs},\"expected_total\":{expected},\"sample\":\"{sample}\"}}",
            times[2], times[0], times[4]
        );
        drop(backend);
    }

    // 3. Parser throughput.
    let query = "bench.get { score == 42 and age >= 30 } | limit 20 | sort name desc";
    if !storage_only {
        let started = Instant::now();
        for _ in 0..100_000 {
            let _ = nova_query::parse(query).unwrap();
        }
        let seconds = started.elapsed().as_secs_f64();
        println!(
            ",\"parse\":{{\"parses\":100000,\"seconds\":{seconds:.3},\"parses_per_second\":{:.0},\"us_per_parse\":{:.2}}}",
            100_000.0 / seconds,
            seconds * 1_000_000.0 / 100_000.0
        );
    }

    // 4. StorageEngine: one document at a time, measured cumulative.
    let storage_dir =
        std::env::temp_dir().join(format!("nova-audit-storage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&storage_dir);
    std::fs::create_dir_all(&storage_dir).unwrap();
    let storage_path = storage_dir.join("engine.pages");
    let mut engine = StorageEngine::open(&storage_path).unwrap();
    let mut cumulative = Vec::new();
    let mut batch_start = Instant::now();
    let total_start = Instant::now();
    let cap = 1600usize;
    let mut per_batch = Vec::new();
    for i in 0..cap {
        engine.insert(&document(i)).unwrap();
        if (i + 1) % 100 == 0 {
            per_batch.push(((i + 1), batch_start.elapsed().as_secs_f64() * 1000.0));
            batch_start = Instant::now();
        }
    }
    let total = total_start.elapsed().as_secs_f64();
    let len = engine.len();
    cumulative.push(len);
    let batches: Vec<String> = per_batch
        .iter()
        .map(|(docs, ms)| format!("{{\"docs\":{docs},\"last_100_ms\":{ms:.1}}}"))
        .collect();
    println!(
        ",\"storage_insert\":{{\"documents\":{cap},\"seconds\":{total:.3},\"docs_per_second\":{:.1},\"len_after\":{len},\"batches\":[{}]}}",
        cap as f64 / total,
        batches.join(",")
    );
    // Durability: only shutdown() syncs.
    let shutdown_started = Instant::now();
    let dir_bytes_before = directory_bytes(&storage_dir);
    engine.shutdown().unwrap();
    println!(
        ",\"storage_shutdown_ms\":{:.1},\"storage_dir_bytes_before_shutdown\":{dir_bytes_before}",
        shutdown_started.elapsed().as_secs_f64() * 1000.0
    );
    let reopened = StorageEngine::open(&storage_path).unwrap();
    println!(",\"storage_len_after_reopen\":{}", reopened.len());
    drop(reopened);
    let _ = std::fs::remove_dir_all(&storage_dir);

    // 5. IndexedBackend over MemoryBackend: whole-tree snapshot + fsync per insert.
    let index_dir = std::env::temp_dir().join(format!("nova-audit-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&index_dir);
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut indexed = IndexedBackend::open(MemoryBackend::new(), &index_dir).unwrap();
    indexed.create_collection("bench").unwrap();
    indexed
        .create_index("idx_score", "bench", &["score".to_owned()])
        .unwrap();
    let mut batches = Vec::new();
    let mut batch_start = Instant::now();
    let total_start = Instant::now();
    for i in 0..1200usize {
        indexed.insert("bench", document(i)).unwrap();
        if (i + 1) % 100 == 0 {
            batches.push(((i + 1), batch_start.elapsed().as_secs_f64() * 1000.0));
            batch_start = Instant::now();
        }
    }
    let total = total_start.elapsed().as_secs_f64();
    let batches: Vec<String> = batches
        .iter()
        .map(|(docs, ms)| format!("{{\"docs\":{docs},\"last_100_ms\":{ms:.1}}}"))
        .collect();
    println!(
        ",\"indexed_insert\":{{\"documents\":1200,\"seconds\":{total:.3},\"docs_per_second\":{:.1},\"batches\":[{}]}}",
        1200.0 / total,
        batches.join(",")
    );
    let (indexed_ms, docs, _) = run_query(&mut indexed, "bench.get { score == 42 } | limit 20");
    println!(
        ",\"indexed_query_ms\":{indexed_ms:.3},\"indexed_query_returned\":{docs},\"index_dir_bytes\":{}",
        directory_bytes(&index_dir)
    );
    drop(indexed);
    let _ = std::fs::remove_dir_all(&index_dir);

    println!("}}");
}

fn directory_bytes(path: &std::path::Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    total += directory_bytes(&entry.path());
                } else {
                    total += meta.len();
                }
            }
        }
    }
    total
}
