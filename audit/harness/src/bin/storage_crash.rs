//! Crash/restart probes for NovaDB's own persistence layers.
//!
//! Modes:
//!   storage-write <file> <n>     insert n docs then `process::exit` (no Drop, no shutdown)
//!   storage-graceful <file> <n>  insert n docs then call shutdown()
//!   storage-reopen <file>        open and print the recovered document count
//!   index-write <dir> <n>        insert n docs through IndexedBackend then exit
//!   index-reopen <dir>           reopen IndexedBackend over an empty MemoryBackend
//!   index-recreate <dir>         try to create the same index again after a restart

use nova_core::document::Document;
use nova_core::nova_value::NovaValue;
use nova_executor::{ExecutionBackend, IndexedBackend, MemoryBackend};
use nova_storage::StorageEngine;

fn document(i: usize) -> Document {
    let mut doc = Document::generated().expect("id");
    doc.insert("name", NovaValue::String(format!("u{i}")));
    doc.insert("score", NovaValue::Int64(((i * 37) % 100) as i64));
    doc
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let mode = arguments.next().expect("mode");
    match mode.as_str() {
        "storage-write" => {
            let path = arguments.next().expect("path");
            let n: usize = arguments.next().expect("n").parse().unwrap();
            let mut engine = StorageEngine::open(&path).unwrap();
            for i in 0..n {
                engine.insert(&document(i)).unwrap();
            }
            println!(
                "{{\"mode\":\"storage-write\",\"requested\":{n},\"len\":{},\"flushed\":false}}",
                engine.len()
            );
            // Exit without running Drop or StorageEngine::shutdown().
            std::process::exit(0);
        }
        "storage-graceful" => {
            let path = arguments.next().expect("path");
            let n: usize = arguments.next().expect("n").parse().unwrap();
            let mut engine = StorageEngine::open(&path).unwrap();
            for i in 0..n {
                engine.insert(&document(i)).unwrap();
            }
            let len = engine.len();
            engine.shutdown().unwrap();
            println!("{{\"mode\":\"storage-graceful\",\"requested\":{n},\"len\":{len},\"flushed\":true}}");
        }
        "storage-reopen" => {
            let path = arguments.next().expect("path");
            match StorageEngine::open(&path) {
                Ok(engine) => {
                    let len = engine.len();
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    println!("{{\"mode\":\"storage-reopen\",\"ok\":true,\"recovered\":{len},\"file_bytes\":{size}}}");
                }
                Err(error) => {
                    println!("{{\"mode\":\"storage-reopen\",\"ok\":false,\"error\":\"{error}\"}}");
                }
            }
        }
        "index-write" => {
            let dir = arguments.next().expect("dir");
            let n: usize = arguments.next().expect("n").parse().unwrap();
            let mut backend = IndexedBackend::open(MemoryBackend::new(), &dir).unwrap();
            backend.create_collection("bench").unwrap();
            backend
                .create_index("idx_score", "bench", &["score".to_owned()])
                .unwrap();
            for i in 0..n {
                backend.insert("bench", document(i)).unwrap();
            }
            println!("{{\"mode\":\"index-write\",\"requested\":{n},\"flushed\":true}}");
        }
        "index-reopen" => {
            let dir = arguments.next().expect("dir");
            let mut backend = IndexedBackend::open(MemoryBackend::new(), &dir).unwrap();
            let definitions = backend.index_definitions();
            let docs = backend.scan("bench").map(|rows| rows.len()).unwrap_or(0);
            println!(
                "{{\"mode\":\"index-reopen\",\"indexes\":{},\"data_documents\":{docs}}}",
                definitions.len()
            );
        }
        "index-recreate" => {
            let dir = arguments.next().expect("dir");
            let mut backend = IndexedBackend::open(MemoryBackend::new(), &dir).unwrap();
            let _ = backend.create_collection("bench");
            let outcome = backend.create_index("idx_score", "bench", &["score".to_owned()]);
            println!(
                "{{\"mode\":\"index-recreate\",\"result\":\"{}\"}}",
                match outcome {
                    Ok(()) => "recreated".to_owned(),
                    Err(error) => format!("error: {error}"),
                }
            );
        }
        other => panic!("unknown mode {other}"),
    }
}
