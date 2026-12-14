use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use nova_client::Client;

fn main() {
    let mut arguments = std::env::args().skip(1);
    let address = arguments.next().expect("address");
    let count: usize = arguments.next().expect("count").parse().expect("count");
    let threads: usize = arguments
        .next()
        .unwrap_or_else(|| "1".to_owned())
        .parse()
        .expect("threads");
    let mut setup = Client::connect(&address).unwrap();
    let _ = setup.execute("create collection bench");

    let failures = Arc::new(AtomicUsize::new(0));
    let started = std::time::Instant::now();
    let mut workers = Vec::new();
    for worker in 0..threads {
        let address = address.clone();
        let failures = Arc::clone(&failures);
        workers.push(std::thread::spawn(move || {
            let mut client = Client::connect(&address).unwrap();
            let start = count * worker / threads;
            let end = count * (worker + 1) / threads;
            for index in start..end {
                let query = format!("bench.insert {{ name: \"u{index}\" }}");
                if let Err(error) = client.execute(query) {
                    failures.fetch_add(1, Ordering::Relaxed);
                    if failures.load(Ordering::Relaxed) < 4 {
                        eprintln!("failure {index}: {error}");
                    }
                }
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "{{\"count\":{count},\"threads\":{threads},\"failures\":{},\"seconds\":{elapsed:.3},\"rate\":{:.1}}}",
        failures.load(Ordering::Relaxed),
        count as f64 / elapsed
    );
}
