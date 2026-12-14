//! Probe for the on-disk `PersistentDatabase` (full-snapshot-per-write engine).
//!
//! Modes:
//!   snapshot <file> <n>   time writing a valid snapshot containing n documents
//!   open <dir>            open a DB, report counts, time one read and one write
//!   load <dir> <n>        insert n documents one statement at a time, report per-op cost
//!
//! Every mode prints one JSON line to stdout.

use std::fs;
use std::path::Path;
use std::time::Instant;

use nova_core::{Document, NovaId, NovaValue};
use nova_executor::MemoryBackend;
use nova_query::parse;
use nova_storage::StorageEngine;

const FORMAT: &str = "novadb-snapshot-v1";

fn record_id(sequence: u64) -> NovaId {
    NovaId::new(sequence, [0; 8])
}

fn next_record(sequence: &mut u64, kind: &str, collection: &str) -> Document {
    *sequence += 1;
    let mut record = Document::new(record_id(*sequence));
    record.insert("kind", kind.into());
    record.insert("collection", collection.into());
    record
}

fn doc(index: usize) -> Document {
    let mut document = Document::new(NovaId::new(index as u64 + 1, [0; 8]));
    document.insert("name", format!("u{index}").into());
    document.insert("age", i64::try_from(18 + (index * 7) % 60).unwrap().into());
    document.insert("score", i64::try_from((index * 37) % 100).unwrap().into());
    document.insert("active", index.is_multiple_of(3).into());
    document.insert("city", "Pune".into());
    document
}

fn populate(n: usize) -> MemoryBackend {
    use nova_executor::ExecutionBackend;
    let mut backend = MemoryBackend::new();
    backend.create_collection("bench").unwrap();
    for index in 0..n {
        backend.insert("bench", doc(index)).unwrap();
    }
    backend
}

/// Mirrors `PersistentDatabase::write_snapshot` for a single "bench" collection.
fn write_snapshot(file: &Path, backend: &mut MemoryBackend) {
    use nova_executor::ExecutionBackend;
    let mut pages = StorageEngine::open(file).unwrap();
    let mut sequence = 0;
    let mut header = Document::new(record_id(sequence));
    header.insert("format", FORMAT.into());
    pages.insert(&header).unwrap();
    let documents = backend.scan("bench").unwrap();
    let marker = next_record(&mut sequence, "collection", "bench");
    pages.insert(&marker).unwrap();
    for document in documents {
        let mut record = next_record(&mut sequence, "document", "bench");
        record.insert("value", NovaValue::Document(document));
        pages.insert(&record).unwrap();
    }
    pages.shutdown().unwrap();
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("snapshot") => {
            let file = &arguments[1];
            let n: usize = arguments[2].parse().unwrap();
            let _ = fs::remove_file(file);
            let mut backend = populate(n);
            let started = Instant::now();
            write_snapshot(Path::new(file), &mut backend);
            let millis = started.elapsed().as_secs_f64() * 1000.0;
            let bytes = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            println!(
                "{{\"mode\":\"snapshot\",\"n\":{n},\"write_ms\":{millis:.1},\"bytes\":{bytes}}}"
            );
        }
        Some("open") => {
            let dir = &arguments[1];
            let started = Instant::now();
            let mut database = nova_executor::PersistentDatabase::open(dir).unwrap();
            let open_ms = started.elapsed().as_secs_f64() * 1000.0;
            let counts = database.collection_counts();
            let count = counts
                .iter()
                .find(|(name, _)| name == "bench")
                .map(|c| c.1)
                .unwrap_or(0);
            let query = parse("bench.get { name == \"u5\" } | limit 1").unwrap();
            let read_started = Instant::now();
            let read = database.execute(&query).unwrap();
            let read_ms = read_started.elapsed().as_secs_f64() * 1000.0;
            let insert = parse(&format!(
                "bench.insert {{ name: \"probe-{}\", age: 30, score: 42 }}",
                std::process::id()
            ))
            .unwrap();
            let write_started = Instant::now();
            database.execute(&insert).unwrap();
            let write_ms = write_started.elapsed().as_secs_f64() * 1000.0;
            println!(
                "{{\"mode\":\"open\",\"n\":{count},\"open_ms\":{open_ms:.1},\"read_ms\":{read_ms:.1},\"single_write_ms\":{write_ms:.1},\"read\":\"{read:?}\"}}"
            );
        }
        Some("load") => {
            let dir = &arguments[1];
            let n: usize = arguments[2].parse().unwrap();
            let mut database = nova_executor::PersistentDatabase::open(dir).unwrap();
            let create = parse("create collection bench").unwrap();
            let _ = database.execute(&create);
            let mut samples = Vec::new();
            let started = Instant::now();
            for index in 0..n {
                let query = parse(&format!(
                    "bench.insert {{ name: \"u{index}\", age: {}, score: {}, active: {} }}",
                    18 + (index * 7) % 60,
                    (index * 37) % 100,
                    index % 3 == 0
                ))
                .unwrap();
                let op = Instant::now();
                database.execute(&query).unwrap();
                samples.push(op.elapsed().as_secs_f64() * 1000.0);
            }
            let total = started.elapsed().as_secs_f64();
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let pick = |p: f64| {
                samples[(((p / 100.0) * (samples.len() - 1) as f64).round() as usize)
                    .min(samples.len() - 1)]
            };
            println!(
                "{{\"mode\":\"load\",\"n\":{n},\"total_seconds\":{total:.3},\"rate\":{:.2},\"p50_ms\":{:.1},\"p95_ms\":{:.1},\"max_ms\":{:.1}}}",
                n as f64 / total,
                pick(50.0),
                pick(95.0),
                samples.last().copied().unwrap_or(0.0)
            );
        }
        Some("query") => {
            let n: usize = arguments[1].parse().unwrap();
            let backend = populate(n);
            let mut database = backend;
            let query = parse("bench.get { score == 42 }").unwrap();
            let started = Instant::now();
            let result = nova_executor::execute(&query, &mut database).unwrap();
            let millis = started.elapsed().as_secs_f64() * 1000.0;
            let count = match result {
                nova_executor::ExecutionResult::Documents(documents) => documents.len(),
                _ => 0,
            };
            let expected = (0..n).filter(|i| (i * 37) % 100 == 42).count();
            println!(
                "{{\"mode\":\"query\",\"n\":{n},\"count\":{count},\"expected\":{expected},\"match\":{},\"ms\":{millis:.1}}}",
                count == expected
            );
        }
        Some("lock") => {
            let dir = &arguments[1];
            let first = nova_executor::PersistentDatabase::open(dir);
            let second = nova_executor::PersistentDatabase::open(dir);
            println!(
                "{{\"mode\":\"lock\",\"first_ok\":{},\"second_ok\":{},\"second_error\":\"{}\"}}",
                first.is_ok(),
                second.is_ok(),
                second
                    .err()
                    .map(|e| e.to_string().replace('"', "'"))
                    .unwrap_or_default()
            );
        }
        Some("loop") => {
            let dir = &arguments[1];
            let mut database = nova_executor::PersistentDatabase::open(dir).unwrap();
            let mut index = 0_u64;
            loop {
                let query = parse(&format!(
                    "bench.insert {{ name: \"crash-{index}\", age: 30, score: 42 }}"
                ))
                .unwrap();
                database.execute(&query).unwrap();
                index += 1;
                if index.is_multiple_of(10) {
                    println!("{{\"committed\":{index}}}");
                }
            }
        }
        _ => {
            eprintln!("usage: persist_probe snapshot <file> <n> | open <dir> | load <dir> <n> | loop <dir>");
            std::process::exit(2);
        }
    }
}
