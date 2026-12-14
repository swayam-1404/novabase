//! Run an indexed, fsync-on-commit load with the audit dataset.
use std::time::Instant;

use nova_executor::{ExecutionResult, PersistentDatabase};
use nova_query::parse;

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("database directory");
    let count = args
        .next()
        .expect("document count")
        .parse::<usize>()
        .expect("count");
    let batch = args
        .next()
        .expect("batch size")
        .parse::<usize>()
        .expect("batch size");
    let mut db = PersistentDatabase::open(&dir).expect("open database");
    db.execute(&parse("create collection bench").unwrap())
        .expect("fresh database required");
    db.execute(&parse("create index by_name on bench (name)").unwrap())
        .unwrap();
    let start = Instant::now();
    for first in (0..count).step_by(batch) {
        let queries =
            (first..(first + batch).min(count))
                .map(|i| {
                    parse(&format!(
            "bench.insert {{name:\"u{i}\", age:{}, score:{}, active:{}, city:\"Pune\"}}",
            18+(i*7)%60,(i*37)%100,i%3==0
        ))
                    .unwrap()
                })
                .collect::<Vec<_>>();
        db.insert_batch(&queries).unwrap();
    }
    let elapsed = start.elapsed().as_secs_f64();
    let started = Instant::now();
    db.checkpoint().unwrap();
    let checkpoint = started.elapsed().as_secs_f64();
    drop(db);
    let started = Instant::now();
    let db = PersistentDatabase::open(&dir).unwrap();
    let reopen = started.elapsed().as_secs_f64();
    assert_eq!(db.collection_counts(), [("bench".into(), count)]);
    let point = parse("bench.get {name == \"u5\"} | limit 1").unwrap();
    let mut times = Vec::new();
    for _ in 0..1000 {
        let t = Instant::now();
        let ExecutionResult::Documents(rows) = db.read(&point).unwrap() else {
            panic!("expected documents")
        };
        assert_eq!(rows.len(), 1);
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!("{count} documents, batch {batch}, {elapsed:.3} s, {:.0} inserts/s, checkpoint {checkpoint:.3} s, reopen {reopen:.3} s, indexed read p50 {:.5} ms",
        f64::from(u32::try_from(count).unwrap())/elapsed,times[500]);
}
