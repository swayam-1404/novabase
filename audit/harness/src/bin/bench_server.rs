use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use nova_client::Client;

fn connect(address: &str) -> Client {
    let mut client = Client::connect(address).expect("client connect");
    if let Ok(token) = std::env::var("NOVADB_TOKEN") {
        client.set_token(token);
    }
    client
}

fn percentile(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let index = (((p / 100.0) * (values.len() - 1) as f64).round() as usize).min(values.len() - 1);
    values[index]
}

fn summarize(mut samples: Vec<f64>, errors: usize) -> String {
    let count = samples.len();
    let mean = if count == 0 {
        0.0
    } else {
        samples.iter().sum::<f64>() / count as f64
    };
    format!(
        "{{\"count\":{count},\"errors\":{errors},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"mean_ms\":{:.3}}}",
        percentile(&mut samples, 50.0),
        percentile(&mut samples, 95.0),
        percentile(&mut samples, 99.0),
        mean
    )
}

fn count_documents(payload: &str) -> usize {
    payload.matches("NovaId(nova_").count()
}

fn expected_score42(n: usize) -> usize {
    (0..n).filter(|i| (i * 37) % 100 == 42).count()
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let address = arguments.next().expect("address");
    let n: usize = arguments.next().expect("n").parse().expect("n");
    let load_threads: usize = arguments
        .next()
        .unwrap_or_else(|| "16".to_owned())
        .parse()
        .expect("threads");
    // Optional comma-separated fields, e.g. `name,score,age`. Without this the
    // run measures the as-shipped, unindexed configuration (collection scans).
    let index_fields: Vec<String> = arguments
        .next()
        .map(|spec| {
            spec.split(',')
                .map(str::trim)
                .filter(|field| !field.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut setup = connect(&address);
    setup.execute("create collection bench").unwrap();

    let failures = Arc::new(AtomicUsize::new(0));
    let load_error_samples: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = Instant::now();
    let mut workers = Vec::new();
    for worker in 0..load_threads {
        let address = address.clone();
        let failures = Arc::clone(&failures);
        let load_error_samples = Arc::clone(&load_error_samples);
        workers.push(std::thread::spawn(move || {
            let mut client = connect(&address);
            let start = n * worker / load_threads;
            let end = n * (worker + 1) / load_threads;
            for index in start..end {
                let query = format!(
                    "bench.insert {{ name: \"u{index}\", age: {}, score: {}, active: {}, city: \"Pune\" }}",
                    18 + (index * 7) % 60,
                    (index * 37) % 100,
                    index % 3 == 0
                );
                if let Err(error) = client.execute(query) {
                    failures.fetch_add(1, Ordering::Relaxed);
                    let mut samples = load_error_samples.lock().unwrap();
                    if samples.len() < 20 {
                        samples.push(error.to_string());
                    }
                }
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    let load_seconds = started.elapsed().as_secs_f64();
    let load_failures = failures.load(Ordering::Relaxed);

    let mut index_build_seconds = 0.0;
    let mut index_failures: Vec<String> = Vec::new();
    if !index_fields.is_empty() {
        let mut setup = connect(&address);
        let started = Instant::now();
        for field in &index_fields {
            if let Err(error) =
                setup.execute(format!("create index bench_{field} on bench ({field})"))
            {
                index_failures.push(format!("{field}: {error}"));
            }
        }
        index_build_seconds = started.elapsed().as_secs_f64();
    }

    let mut client = connect(&address);
    let error_samples: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let count_started = Instant::now();
    let score_payload = client
        .execute("bench.get { score == 42 }")
        .map(|response| response.payload)
        .unwrap_or_default();
    let count_seconds = count_started.elapsed().as_secs_f64();
    let score_count = count_documents(&score_payload);
    let score_expected = expected_score42(n);
    let score_match = score_count == score_expected;
    drop(score_payload);

    let ops = if n <= 100_000 { 100 } else { 10 };
    let crud_ops = if n <= 100_000 { 50 } else { 5 };

    let mut point_times = Vec::new();
    let mut point_errors = 0;
    for index in 0..ops {
        let name = format!("u{}", (index * 7919) % n);
        let query = format!("bench.get {{ name == \"{name}\" }} | limit 1");
        let started = Instant::now();
        match client.execute(query) {
            Ok(response) => {
                if count_documents(&response.payload) != 1 || !response.payload.contains(&name) {
                    point_errors += 1;
                }
            }
            Err(_) => point_errors += 1,
        }
        point_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut score_times = Vec::new();
    let mut score_errors = 0;
    for _ in 0..ops {
        let started = Instant::now();
        match client.execute("bench.get { score == 42 } | limit 20") {
            Ok(response) => {
                let docs = count_documents(&response.payload);
                if docs == 0 || docs > 20 {
                    score_errors += 1;
                }
            }
            Err(_) => score_errors += 1,
        }
        score_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut range_times = Vec::new();
    let mut range_errors = 0;
    for _ in 0..ops {
        let started = Instant::now();
        match client.execute("bench.get { age >= 30 and age <= 40 } | limit 20") {
            Ok(response) => {
                let docs = count_documents(&response.payload);
                if docs == 0 || docs > 20 {
                    range_errors += 1;
                }
            }
            Err(_) => range_errors += 1,
        }
        range_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut scan_times = Vec::new();
    let mut scan_errors = 0;
    for _ in 0..ops.min(10) {
        let started = Instant::now();
        match client.execute("bench.get { active == true } | limit 20") {
            Ok(response) => {
                if count_documents(&response.payload) != 20 {
                    scan_errors += 1;
                }
            }
            Err(_) => scan_errors += 1,
        }
        scan_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut update_times = Vec::new();
    let mut update_errors = 0;
    for index in 0..crud_ops {
        let name = format!("u{}", (index * 3571) % n);
        let started = Instant::now();
        match client.execute(format!(
            "bench.update {{ name == \"{name}\" }} | set score = score + 1"
        )) {
            Ok(response) => {
                if !response.payload.starts_with("Updated(1)") {
                    update_errors += 1;
                }
            }
            Err(_) => update_errors += 1,
        }
        update_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut delete_times = Vec::new();
    let mut delete_errors = 0;
    for index in 0..crud_ops {
        let name = format!("u{}", n - 1 - index);
        let started = Instant::now();
        match client.execute(format!("bench.delete {{ name == \"{name}\" }}")) {
            Ok(response) => {
                if !response.payload.starts_with("Deleted(1)") {
                    delete_errors += 1;
                }
            }
            Err(_) => delete_errors += 1,
        }
        delete_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let thread_counts: Vec<usize> = if n >= 1_000_000 {
        vec![1, 4]
    } else {
        vec![1, 4, 8, 16]
    };
    let per_thread = if n >= 1_000_000 { 2 } else { 10 };
    let mut concurrency = Vec::new();
    for threads in thread_counts {
        let started = Instant::now();
        let counter = Arc::new(AtomicUsize::new(0));
        let errors = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for worker in 0..threads {
            let address = address.clone();
            let counter = Arc::clone(&counter);
            let errors = Arc::clone(&errors);
            let error_samples = Arc::clone(&error_samples);
            handles.push(std::thread::spawn(move || {
                let mut client = connect(&address);
                for index in 0..per_thread {
                    let name = format!("u{}", (worker * 97 + index * 13) % n);
                    match client.execute(format!("bench.get {{ name == \"{name}\" }} | limit 1")) {
                        Ok(response) => {
                            if count_documents(&response.payload) == 1 {
                                counter.fetch_add(1, Ordering::Relaxed);
                            } else {
                                errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(error) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            let mut samples = error_samples.lock().unwrap();
                            if samples.len() < 10 {
                                samples.push(error.to_string());
                            }
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let seconds = started.elapsed().as_secs_f64();
        concurrency.push(format!(
            "{{\"threads\":{threads},\"qps\":{:.1},\"ops\":{},\"errors\":{}}}",
            counter.load(Ordering::Relaxed) as f64 / seconds,
            counter.load(Ordering::Relaxed),
            errors.load(Ordering::Relaxed)
        ));
    }

    let samples = error_samples.lock().unwrap().clone();
    let samples_json = samples
        .iter()
        .map(|sample| format!("\"{}\"", sample.replace('"', "'").replace('\n', " ")))
        .collect::<Vec<_>>()
        .join(",");
    let load_samples = load_error_samples.lock().unwrap().clone();
    let load_samples_json = load_samples
        .iter()
        .map(|sample| format!("\"{}\"", sample.replace('"', "'").replace('\n', " ")))
        .collect::<Vec<_>>()
        .join(",");
    let index_json = index_fields
        .iter()
        .map(|field| format!("\"{field}\""))
        .collect::<Vec<_>>()
        .join(",");
    let index_failures_json = index_failures
        .iter()
        .map(|sample| format!("\"{}\"", sample.replace('"', "'").replace('\n', " ")))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{{\"engine\":\"novadb-server\",\"n\":{n},\"load_threads\":{load_threads},\"load_seconds\":{load_seconds:.3},\"load_rate\":{:.1},\"load_failures\":{load_failures},\"indexed_fields\":[{index_json}],\"index_build_seconds\":{index_build_seconds:.3},\"index_failures\":[{index_failures_json}],\"count_seconds\":{count_seconds:.3},\"score_count\":{score_count},\"score_expected\":{score_expected},\"score_match\":{score_match},\"point\":{},\"index_equality\":{},\"index_range\":{},\"scan\":{},\"update\":{},\"delete\":{},\"concurrency\":[{}],\"error_samples\":[{samples_json}],\"load_error_samples\":[{load_samples_json}]}}",
        n as f64 / load_seconds,
        summarize(point_times, point_errors),
        summarize(score_times, score_errors),
        summarize(range_times, range_errors),
        summarize(scan_times, scan_errors),
        summarize(update_times, update_errors),
        summarize(delete_times, delete_errors),
        concurrency.join(",")
    );
}
