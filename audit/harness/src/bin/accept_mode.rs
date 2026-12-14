//! Reproduces a Windows-specific defect in `NovaServer::serve`:
//! the listener is put in non-blocking mode, and on Windows the accepted
//! `TcpStream` inherits that mode. `configure_stream` only sets SO_RCVTIMEO /
//! SO_SNDTIMEO, which does not switch the socket back to blocking, so
//! `read_request` can return `WouldBlock` before the client's bytes arrive.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

fn mock_server(listener: TcpListener, delay: Duration) -> String {
    let mut stream = None;
    while stream.is_none() {
        match listener.accept() {
            Ok((accepted, _)) => stream = Some(accepted),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return format!("accept error: {error}"),
        }
    }
    let mut stream = stream.unwrap();
    if !delay.is_zero() {
        thread::sleep(delay);
    }
    // Same calls NovaServer::configure_stream makes today.
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut header = [0_u8; 24];
    match stream.read_exact(&mut header) {
        Ok(()) => format!("read_ok magic={:?}", &header[..4]),
        Err(error) => format!("read_err kind={:?} raw={error}", error.kind()),
    }
}

fn probe(label: &str, client_delay: Duration, server_delay: Duration) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        thread::sleep(client_delay);
        let _ = stream.write_all(&[0_u8; 70]);
        let _ = stream.flush();
        thread::sleep(Duration::from_millis(200));
    });
    let outcome = mock_server(listener, server_delay);
    client.join().unwrap();
    println!("{label}: {outcome}");
}

fn main() {
    probe(
        "client sends immediately, server reads immediately",
        Duration::ZERO,
        Duration::ZERO,
    );
    probe(
        "client waits 100ms after connect",
        Duration::from_millis(100),
        Duration::ZERO,
    );
    probe(
        "server sleeps 10ms (poll gap) before reading",
        Duration::ZERO,
        Duration::from_millis(10),
    );
}
