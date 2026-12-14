//! Runs the real `NovaServer` with a configurable accept poll interval so the
//! audit can attribute the ~10 ms per-query latency floor to the accept loop
//! rather than to the query engine.

use std::time::Duration;

use nova_executor::MemoryBackend;
use nova_server::{NovaServer, ServerConfig};

fn main() {
    let mut arguments = std::env::args().skip(1);
    let address = arguments.next().expect("address");
    let poll_ms: u64 = arguments
        .next()
        .unwrap_or_else(|| "10".to_owned())
        .parse()
        .expect("poll ms");
    let max_connections: usize = arguments
        .next()
        .unwrap_or_else(|| "64".to_owned())
        .parse()
        .expect("max connections");
    let config = ServerConfig {
        poll_interval: Duration::from_millis(poll_ms),
        max_connections,
        ..ServerConfig::default()
    };
    let server = NovaServer::bind(&address, MemoryBackend::new(), config).expect("bind");
    eprintln!("serving {address} poll_interval={poll_ms}ms max_connections={max_connections}");
    server.serve().expect("serve");
}
