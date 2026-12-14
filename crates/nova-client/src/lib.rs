//! Synchronous NovaDB SDK client for the versioned TCP protocol.

#![forbid(unsafe_code)]

use std::fmt;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use nova_core::error::{NovaError, Result};
use nova_server::{encode_request, read_response, ErrorCode, Request};

const DEFAULT_MAX_RESPONSE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientResponse {
    pub request_id: u64,
    pub payload: String,
}

pub struct Client {
    address: SocketAddr,
    token: Option<String>,
    timeout: Duration,
    maximum_response_bytes: usize,
    next_request_id: u64,
    stream: Option<(TcpStream, Instant)>,
    keep_alive: Option<bool>,
}

impl fmt::Debug for Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Client")
            .field("address", &self.address)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .field("maximum_response_bytes", &self.maximum_response_bytes)
            .field("next_request_id", &self.next_request_id)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Resolves a server address using safe default limits.
    ///
    /// # Errors
    /// Returns a typed resolution error or `InvalidArgument` for no address.
    pub fn connect(address: impl ToSocketAddrs) -> Result<Self> {
        let address = address.to_socket_addrs()?.next().ok_or_else(|| {
            NovaError::InvalidArgument("server address resolved empty".to_owned())
        })?;
        Ok(Self {
            address,
            token: None,
            timeout: Duration::from_secs(5),
            maximum_response_bytes: DEFAULT_MAX_RESPONSE,
            next_request_id: 1,
            stream: None,
            keep_alive: None,
        })
    }

    pub fn set_token(&mut self, token: impl Into<String>) {
        self.stream = None;
        self.keep_alive = None;
        self.token = Some(token.into());
    }

    pub fn clear_token(&mut self) {
        self.stream = None;
        self.keep_alive = None;
        self.token = None;
    }

    /// Sets positive socket and response-size limits.
    ///
    /// # Errors
    /// Returns `InvalidArgument` for a zero timeout or response limit.
    pub fn set_limits(&mut self, timeout: Duration, maximum_response_bytes: usize) -> Result<()> {
        if timeout.is_zero() || maximum_response_bytes == 0 {
            return Err(NovaError::InvalidArgument(
                "client timeout and response limit must be positive".to_owned(),
            ));
        }
        self.stream = None;
        self.timeout = timeout;
        self.maximum_response_bytes = maximum_response_bytes;
        Ok(())
    }

    /// Sends one `NovaQL` query over a persistent session when supported.
    /// Transport errors after sending do not imply that a write rolled back.
    ///
    /// # Errors
    /// Returns typed network, protocol, auth, busy, parse, or execution errors.
    pub fn execute(&mut self, query: impl Into<String>) -> Result<ClientResponse> {
        let request_id = self.next_request_id;
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or_else(|| NovaError::InvalidState("client request id overflow".to_owned()))?;
        let request = Request {
            request_id,
            auth_token: self.token.clone(),
            query: query.into(),
        };
        let encoded = encode_request(&request)?;
        let mut stream = match self.stream.take() {
            Some((stream, used)) if used.elapsed() < self.timeout.min(Duration::from_secs(4)) => {
                stream
            }
            _ => self.open_session()?,
        };
        let unknown = |error| {
            NovaError::InvalidState(format!(
                "request {request_id} outcome unknown after send: {error}"
            ))
        };
        stream
            .write_all(&encoded)
            .map_err(|e| unknown(NovaError::from(e)))?;
        let response = read_response(&mut stream, self.maximum_response_bytes).map_err(unknown)?;
        if response.request_id == 0 && matches!(&response.outcome, Err((ErrorCode::Busy, _))) {
            return Err(NovaError::InvalidState(
                "server connection limit reached before execution".into(),
            ));
        }
        if response.request_id != request_id {
            return Err(unknown(NovaError::Corruption(format!(
                "response id {} does not match request id {request_id}",
                response.request_id
            ))));
        }
        if self.keep_alive == Some(true) {
            self.stream = Some((stream, Instant::now()));
        }
        match response.outcome {
            Ok(payload) => Ok(ClientResponse {
                request_id,
                payload,
            }),
            Err((code, message)) => Err(map_server_error(code, message)),
        }
    }
    /// Submits a mutation using a caller-owned key. Reuse the exact key and
    /// query when resolving a lost acknowledgement on a durable server.
    ///
    /// # Errors
    /// Returns typed server or transport errors. The caller owns retry policy.
    pub fn execute_once(&mut self, key: nova_core::NovaId, query: &str) -> Result<ClientResponse> {
        self.execute(format!(":once {key} {query}"))
    }

    fn socket(&self) -> Result<TcpStream> {
        let stream = TcpStream::connect_timeout(&self.address, self.timeout)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    fn open_session(&mut self) -> Result<TcpStream> {
        let mut stream = self.socket()?;
        if self.keep_alive == Some(false) {
            return Ok(stream);
        }
        let probe = Request {
            request_id: 0,
            auth_token: self.token.clone(),
            query: ":capabilities".into(),
        };
        stream.write_all(&encode_request(&probe)?)?;
        let reply = read_response(&mut stream, self.maximum_response_bytes.max(1024))?;
        if reply.request_id != 0 {
            return Err(NovaError::Corruption(
                "capabilities response id mismatch".into(),
            ));
        }
        match reply.outcome {
            Ok(ref payload) if payload == "persistent-v1" => {
                self.keep_alive = Some(true);
                Ok(stream)
            }
            Err((ErrorCode::Parse, _)) => {
                self.keep_alive = Some(false);
                self.socket()
            }
            Err((code, error)) => Err(map_server_error(code, error)),
            Ok(_) => Err(NovaError::Unsupported(
                "unrecognized server capabilities".into(),
            )),
        }
    }
}

fn map_server_error(code: ErrorCode, message: String) -> NovaError {
    match code {
        ErrorCode::Authentication => NovaError::Auth(message),
        ErrorCode::Authorization => NovaError::PermissionDenied(message),
        ErrorCode::Protocol => NovaError::Corruption(message),
        ErrorCode::Parse | ErrorCode::Execution => NovaError::InvalidArgument(message),
        ErrorCode::Busy | ErrorCode::CommitUnknown => NovaError::InvalidState(message),
        ErrorCode::Internal => NovaError::Internal(message),
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use nova_executor::{ExecutionBackend, MemoryBackend};
    use nova_server::{NovaServer, ServerConfig};

    use super::*;

    #[test]
    fn client_executes_correlated_requests_and_maps_errors() {
        let mut backend = MemoryBackend::new();
        backend.create_collection("students").unwrap();
        let server = NovaServer::bind("127.0.0.1:0", backend, ServerConfig::default()).unwrap();
        let address = server.local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let server_thread = thread::spawn(move || server.serve());
        let mut client = Client::connect(address).unwrap();
        let first = client.execute("students.get {}").unwrap();
        let second = client.execute("students.get {}").unwrap();
        assert_eq!((first.request_id, second.request_id), (1, 2));
        assert!(first.payload.starts_with("Documents("));
        assert!(matches!(
            client.execute("invalid query"),
            Err(NovaError::InvalidArgument(_))
        ));
        shutdown.shutdown();
        server_thread.join().unwrap().unwrap();
    }

    #[test]
    fn token_is_redacted_and_limits_are_validated() {
        let mut client = Client::connect("127.0.0.1:7400").unwrap();
        client.set_token("secret-token");
        let debug = format!("{client:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("secret-token"));
        assert!(client.set_limits(Duration::ZERO, 1).is_err());
        assert!(client.set_limits(Duration::from_secs(1), 0).is_err());
    }
}
