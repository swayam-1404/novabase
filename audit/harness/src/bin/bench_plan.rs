//! Compare identical bounded range queries before and after adding an index.
use std::time::Instant;

use nova_executor::{ExecutionResult, PersistentDatabase};
use nova_query::parse;

fn measure(
    database: &PersistentDatabase,
    text: &str,
    expected: Option<&ExecutionResult>,
) -> (ExecutionResult, f64, f64) {
    let query = parse(text).unwrap();
    let answer = database.read(&query).unwrap();
    if let Some(expected) = expected {
        assert_eq!(expected, &answer);
    }
    let mut samples = [0.0; 12];
    for measured in &mut samples {
        let started = Instant::now();
        let result = database.read(&query).unwrap();
        *measured = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(result, answer);
    }
    samples.sort_by(f64::total_cmp);
    let middle = f64::midpoint(samples[5], samples[6]);
    (answer, middle, samples[11])
}

fn main() {
    let dir = std::env::args().nth(1).expect("unindexed 1M audit fixture");
    let mut database = PersistentDatabase::open(dir).unwrap();
    let counts = database.collection_counts();
    assert!(matches!(counts.as_slice(), [(name, 999_995 | 1_000_000)] if name == "bench"));

    let query = r#"bench.get { name >= "u899901" and name < "u899909" }"#;
    let explain = parse(&format!("explain {query}")).unwrap();
    let ExecutionResult::Explained(before) = database.read(&explain).unwrap() else {
        panic!("expected scan plan")
    };
    assert!(before.starts_with("CollectionScan"));
    let (expected, scan_p50, scan_p95) = measure(&database, query, None);
    assert!(matches!(&expected, ExecutionResult::Documents(rows) if rows.len() == 8));
    database
        .execute(&parse("create index audit_name on bench (name)").unwrap())
        .unwrap();
    let ExecutionResult::Explained(after) = database.read(&explain).unwrap() else {
        panic!("expected interval plan")
    };
    assert!(after.starts_with("IndexInterval"));
    let (_, index_p50, index_p95) = measure(&database, query, Some(&expected));
    println!(
        "{{\"documents\":{},\"matching\":8,\"samples_per_plan\":12,\"scan_p50_ms\":{scan_p50:.5},\"scan_p95_ms\":{scan_p95:.5},\"index_p50_ms\":{index_p50:.5},\"index_p95_ms\":{index_p95:.5}}}",
        counts[0].1
    );
    eprintln!("{before}\n{after}");
}
