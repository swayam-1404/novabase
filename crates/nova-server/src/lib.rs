//! Bounded single-node TCP server for the NovaDB wire protocol.

#![forbid(unsafe_code)]

mod insert_queue;
mod protocol;

use mio::{Events, Interest, Poll, Token, Waker};
use std::fmt::Write as _;
use std::io;
use std::marker::PhantomData;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nova_auth::{AuthService, Permission};
use nova_core::error::{NovaError, Result};
use nova_core::NovaId;
use nova_executor::{execute, ExecutionBackend, ExecutionResult, PersistentDatabase};
use nova_query::{Command, Query};
use sha2::{Digest, Sha256};

pub use protocol::{
    encode_request, read_request, read_response, write_response, ErrorCode, Request, Response,
};

/// Bounded server resource and timeout settings.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub max_connections: usize,
    pub max_payload_bytes: usize,
    pub connection_timeout: Duration,
    /// Retained for source compatibility. Accept is event-driven.
    pub poll_interval: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_connections: 64,
            max_payload_bytes: 1024 * 1024,
            connection_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(10),
        }
    }
}

/// Cloneable graceful-shutdown signal.
#[derive(Debug, Clone)]
pub struct ShutdownHandle {
    stopped: Arc<AtomicBool>,
    wake: Arc<Waker>,
}

impl ShutdownHandle {
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.wake();
    }
}

type Outcome = std::result::Result<String, (ErrorCode, String)>;
struct Receipt {
    key: NovaId,
    fingerprint: String,
}
type Handler = dyn Fn(Option<&Query>, Option<&Receipt>, usize) -> Outcome + Send + Sync;
const LISTENER: Token = Token(0);
const STOP: Token = Token(1);

/// A bound server that owns its backend and listener.
pub struct NovaServer<B> {
    listener: mio::net::TcpListener,
    poll: Poll,
    config: ServerConfig,
    shutdown: ShutdownHandle,
    auth: Option<Arc<AuthService>>,
    handler: Arc<Handler>,
    backend: PhantomData<fn() -> B>,
}

impl<B: ExecutionBackend + Send + 'static> NovaServer<B> {
    /// Binds an anonymous loopback server.
    ///
    /// # Errors
    /// Returns an invalid configuration, resolution or bind error.
    pub fn bind(address: impl ToSocketAddrs, backend: B, config: ServerConfig) -> Result<Self> {
        Self::bind_serialized(address, backend, config, None)
    }

    /// Binds a loopback server requiring bearer authorization.
    ///
    /// # Errors
    /// Returns an invalid configuration, resolution or bind error.
    pub fn bind_authenticated(
        address: impl ToSocketAddrs,
        backend: B,
        config: ServerConfig,
        auth: Arc<AuthService>,
    ) -> Result<Self> {
        Self::bind_serialized(address, backend, config, Some(auth))
    }

    fn bind_serialized(
        address: impl ToSocketAddrs,
        backend: B,
        config: ServerConfig,
        auth: Option<Arc<AuthService>>,
    ) -> Result<Self> {
        let backend = Mutex::new(backend);
        Self::bind_with_engine(address, config, auth, move |query, receipt, limit| {
            if receipt.is_some() {
                return Err((
                    ErrorCode::Execution,
                    "durable receipts require a persistent database".into(),
                ));
            }
            let mut backend = backend.lock().map_err(|_| poisoned())?;
            if let Some(query) = query {
                let result = execute(query, &mut *backend);
                drop(backend);
                return serialize(result, limit);
            }
            serialize_catalog(backend.collection_counts(), limit)
        })
    }
}

impl NovaServer<PersistentDatabase> {
    /// Binds the durable backend with shared readers and one writer.
    ///
    /// # Errors
    /// Returns an invalid configuration, resolution or bind error.
    pub fn bind_database(
        address: impl ToSocketAddrs,
        database: PersistentDatabase,
        config: ServerConfig,
        auth: Arc<AuthService>,
    ) -> Result<Self> {
        let database = Arc::new(RwLock::new(database));
        let inserts = insert_queue::InsertQueue::new(Arc::clone(&database))?;
        let timeout = config.connection_timeout;
        Self::bind_with_engine(address, config, Some(auth), move |query, receipt, limit| {
            let Some(query) = query else {
                return serialize_catalog(
                    Some(database.read().map_err(|_| poisoned())?.collection_counts()),
                    limit,
                );
            };
            let deadline = Some(Instant::now() + timeout);
            if let Some(receipt) = receipt {
                return database
                    .write()
                    .map_err(|_| poisoned())?
                    .execute_once(query, receipt.key, &receipt.fingerprint, deadline)
                    .map_err(|e| execution_error(&e));
            }
            if !query.explain && matches!(query.command, Command::Insert { .. }) {
                return serialize(
                    inserts.submit(query.clone(), Instant::now() + timeout),
                    limit,
                );
            }
            let result = if query.explain || matches!(query.command, Command::Get { .. }) {
                database
                    .read()
                    .map_err(|_| poisoned())?
                    .read_before(query, deadline)
            } else {
                database
                    .write()
                    .map_err(|_| poisoned())?
                    .execute_before(query, deadline)
            };
            serialize(result, limit)
        })
    }
}

impl<B> NovaServer<B> {
    fn bind_with_engine(
        address: impl ToSocketAddrs,
        config: ServerConfig,
        auth: Option<Arc<AuthService>>,
        handler: impl Fn(Option<&Query>, Option<&Receipt>, usize) -> Outcome + Send + Sync + 'static,
    ) -> Result<Self> {
        if config.max_connections == 0
            || config.max_payload_bytes == 0
            || config.connection_timeout.is_zero()
            || config.connection_timeout > Duration::from_secs(300)
        {
            return Err(NovaError::InvalidArgument(
                "invalid server resource limits".into(),
            ));
        }
        let address=address.to_socket_addrs()?.find(|address|address.ip().is_loopback())
            .ok_or_else(||NovaError::InvalidArgument("plain NovaDB TCP requires a loopback listener, use an authenticated encrypted tunnel".into()))?;
        let mut listener = mio::net::TcpListener::bind(address)?;
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;
        let wake = Waker::new(poll.registry(), STOP)?;
        Ok(Self {
            listener,
            poll,
            config,
            auth,
            handler: Arc::new(handler),
            backend: PhantomData,
            shutdown: ShutdownHandle {
                stopped: Arc::new(AtomicBool::new(false)),
                wake: Arc::new(wake),
            },
        })
    }

    /// Returns the actual listener address.
    ///
    /// # Errors
    /// Returns a typed socket error.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Serves requests until shutdown. Idle sessions are closed on shutdown.
    ///
    /// # Errors
    /// Returns a listener, thread creation, or worker panic error.
    pub fn serve(mut self) -> Result<()> {
        let mut workers = Vec::new();
        let result = self.accept_loop(&mut workers);
        self.shutdown.stopped.store(true, Ordering::Release);
        for worker in workers {
            worker
                .join()
                .map_err(|_| NovaError::Internal("server worker panicked".into()))?;
        }
        result
    }

    fn accept_loop(&mut self, workers: &mut Vec<JoinHandle<()>>) -> Result<()> {
        let mut events = Events::with_capacity(16);
        while !self.shutdown.stopped.load(Ordering::Acquire) {
            if let Err(error) = self.poll.poll(&mut events, None) {
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            if !events.iter().any(|e| e.token() == LISTENER) {
                continue;
            }
            while !self.shutdown.stopped.load(Ordering::Acquire) {
                let stream = match self.listener.accept() {
                    Ok((stream, _)) => TcpStream::from(stream),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        continue
                    }
                    Err(error) => return Err(error.into()),
                };
                workers.retain(|worker| !worker.is_finished());
                if workers.len() >= self.config.max_connections {
                    // Never block the accept loop on the overloaded client.
                    // One small best-effort response is enough to signal busy.
                    let _ = write_response(
                        &mut &stream,
                        &Response {
                            request_id: 0,
                            outcome: Err((
                                ErrorCode::Busy,
                                "server connection limit reached".into(),
                            )),
                        },
                    );
                    continue;
                }
                let stopped = Arc::clone(&self.shutdown.stopped);
                let config = self.config.clone();
                let handler = Arc::clone(&self.handler);
                let auth = self.auth.clone();
                let worker =
                    thread::Builder::new()
                        .name("novadb-session".into())
                        .spawn(move || {
                            let _ = handle_connection(
                                &stream,
                                &config,
                                auth.as_deref(),
                                &handler,
                                &stopped,
                            );
                        })?;
                workers.push(worker);
            }
        }
        Ok(())
    }
}

fn poisoned() -> (ErrorCode, String) {
    (ErrorCode::Internal, "database lock poisoned".into())
}

struct BoundedText {
    text: String,
    limit: usize,
}

impl std::fmt::Write for BoundedText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if text.len() > self.limit.saturating_sub(self.text.len()) {
            return Err(std::fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

fn execution_error(error: &NovaError) -> (ErrorCode, String) {
    let code = if matches!(error,NovaError::InvalidState(message) if message.starts_with("commit "))
    {
        ErrorCode::CommitUnknown
    } else {
        ErrorCode::Execution
    };
    (code, error.to_string())
}

fn serialize(result: Result<ExecutionResult>, limit: usize) -> Outcome {
    let result = result.map_err(|e| execution_error(&e))?;
    // Mutations return bounded acknowledgements. A client-side response cap
    // can still fail, in which case the SDK reports an unknown outcome.
    let mut buf = BoundedText {
        text: String::new(),
        limit,
    };
    if matches!(
        result,
        ExecutionResult::Documents(_) | ExecutionResult::Explained(_)
    ) {
        write!(buf, "{result:?}").map_err(|_| {
            (
                ErrorCode::Execution,
                "response exceeds limit; request fewer documents".into(),
            )
        })?;
        Ok(buf.text)
    } else {
        Ok(format!("{result:?}"))
    }
}

fn serialize_catalog(counts: Option<Vec<(String, usize)>>, limit: usize) -> Outcome {
    let counts = counts.ok_or_else(|| (ErrorCode::Execution, "Catalog unavailable".into()))?;
    let mut result = BoundedText {
        text: String::new(),
        limit,
    };
    for (name, count) in counts {
        if name.contains(['\n', '\r', '\t']) {
            return Err((ErrorCode::Execution, "Invalid collection name".into()));
        }
        writeln!(result, "{name}\t{count}")
            .map_err(|_| (ErrorCode::Execution, "Collection list exceeds limit".into()))?;
    }
    Ok(result.text)
}

struct FrameIo<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
    stopped: &'a AtomicBool,
}
impl FrameIo<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let d = self.deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(d)
    }
}
impl io::Read for FrameIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            // Use bounded receive waits so a Windows worker can observe shutdown
            // even when the socket is idle. Accept itself has no polling timer.
            self.stream
                .set_read_timeout(Some(self.remaining()?.min(Duration::from_millis(250))))?;
            match self.stream.read(buf) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) => {}
                result => return result,
            }
        }
    }
}
impl io::Write for FrameIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn handle_connection(
    stream: &TcpStream,
    config: &ServerConfig,
    auth: Option<&AuthService>,
    handler: &Arc<Handler>,
    stopped: &AtomicBool,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    loop {
        let mut io = FrameIo {
            stream,
            deadline: Instant::now() + config.connection_timeout,
            stopped,
        };
        let request = match read_request(&mut io, config.max_payload_bytes) {
            Ok(request) => request,
            Err(NovaError::Io(_)) => return Ok(()),
            Err(error) => {
                return write_response(
                    &mut io,
                    &Response {
                        request_id: 0,
                        outcome: Err((ErrorCode::Protocol, error.to_string())),
                    },
                );
            }
        };
        let outcome = dispatch(&request, auth, handler, 16 * 1024 * 1024);
        io.deadline = Instant::now() + config.connection_timeout;
        write_response(
            &mut io,
            &Response {
                request_id: request.request_id,
                outcome,
            },
        )?;
    }
}

fn dispatch(
    request: &Request,
    auth: Option<&AuthService>,
    handler: &Arc<Handler>,
    limit: usize,
) -> Outcome {
    let token = request.auth_token.as_deref();
    match request.query.as_str() {
        ":capabilities" => {
            authorize(auth, token, None)?;
            Ok("persistent-v1".into())
        }
        ":collections" => {
            authorize(auth, token, None)?;
            handler(None, None, limit)
        }
        source => {
            let (source, key) = if let Some(rest) = source.strip_prefix(":once ") {
                let (id, query) = rest.split_once(' ').ok_or_else(|| {
                    (
                        ErrorCode::Parse,
                        "expected a receipt key and a statement".into(),
                    )
                })?;
                let key = id
                    .parse::<NovaId>()
                    .map_err(|e| (ErrorCode::Parse, e.to_string()))?;
                (query, Some(key))
            } else {
                (source, None)
            };
            let query = nova_query::parse(source).map_err(|e| (ErrorCode::Parse, e.to_string()))?;
            let principal = authorize(auth, token, Some(&query.command))?;
            let receipt = key.map(|key| {
                let mut digest = Sha256::new();
                digest.update(principal.unwrap_or_default().as_bytes());
                digest.update([0]);
                digest.update(source.as_bytes());
                Receipt {
                    key,
                    fingerprint: format!("{:x}", digest.finalize()),
                }
            });
            handler(Some(&query), receipt.as_ref(), limit)
        }
    }
}

fn authorize(
    auth: Option<&AuthService>,
    token: Option<&str>,
    command: Option<&Command>,
) -> std::result::Result<Option<String>, (ErrorCode, String)> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    let token = token.ok_or_else(|| {
        (
            ErrorCode::Authentication,
            "authentication token required".to_owned(),
        )
    })?;
    let permission = match command {
        None => Permission::Read,
        Some(command) => match command {
            Command::Get { .. } => Permission::Read,
            Command::Insert { .. } | Command::Update { .. } | Command::Delete { .. } => {
                Permission::Write
            }
            Command::CreateCollection { .. }
            | Command::DropCollection { .. }
            | Command::CreateIndex { .. }
            | Command::DropIndex { .. } => Permission::Manage,
        },
    };
    auth.authorize(token, permission)
        .map(|principal| Some(principal.username))
        .map_err(|error| match error {
            NovaError::PermissionDenied(_) => (ErrorCode::Authorization, error.to_string()),
            NovaError::Auth(_) => (ErrorCode::Authentication, error.to_string()),
            other => (ErrorCode::Internal, other.to_string()),
        })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use nova_executor::{ExecutionBackend, MemoryBackend};

    use super::*;

    #[test]
    fn protocol_round_trips_and_rejects_corruption_and_limits() {
        let request = Request {
            request_id: 42,
            auth_token: Some("token".to_owned()),
            query: "students.get {}".to_owned(),
        };
        let encoded = encode_request(&request).unwrap();
        assert_eq!(
            read_request(&mut Cursor::new(&encoded), 100).unwrap(),
            request
        );
        assert!(read_request(&mut Cursor::new(&encoded), 2).is_err());
        let mut corrupt = encoded;
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(read_request(&mut Cursor::new(corrupt), 100).is_err());
    }

    #[test]
    fn tcp_server_executes_queries_reports_parse_errors_and_shuts_down() {
        let mut backend = MemoryBackend::new();
        backend.create_collection("students").unwrap();
        let server = NovaServer::bind("127.0.0.1:0", backend, ServerConfig::default()).unwrap();
        let address = server.local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || server.serve());

        let response = send(address, 7, None, "students.get {}");
        assert_eq!(response.request_id, 7);
        assert!(response.outcome.unwrap().starts_with("Documents("));

        let response = send(address, 8, None, "not valid NovaQL");
        assert_eq!(response.request_id, 8);
        assert!(matches!(response.outcome, Err((ErrorCode::Parse, _))));
        shutdown.shutdown();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn authenticated_server_enforces_roles_before_execution() {
        let auth = Arc::new(AuthService::new().unwrap());
        auth.create_user("reader", "reader-password", nova_auth::Role::ReadOnly)
            .unwrap();
        let token = auth
            .authenticate("reader", "reader-password")
            .unwrap()
            .into_string();
        let mut backend = MemoryBackend::new();
        backend.create_collection("students").unwrap();
        let server =
            NovaServer::bind_authenticated("127.0.0.1:0", backend, ServerConfig::default(), auth)
                .unwrap();
        let address = server.local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || server.serve());
        assert!(matches!(
            send(address, 1, None, "students.get {}").outcome,
            Err((ErrorCode::Authentication, _))
        ));
        assert!(send(address, 2, Some(&token), "students.get {}")
            .outcome
            .is_ok());
        assert!(matches!(
            send(address, 3, Some(&token), "students.insert {name: \"Ada\"}").outcome,
            Err((ErrorCode::Authorization, _))
        ));
        assert!(matches!(
            send(address, 4, None, ":collections").outcome,
            Err((ErrorCode::Authentication, _))
        ));
        assert_eq!(
            send(address, 5, Some(&token), ":collections")
                .outcome
                .unwrap(),
            "students\t0\n"
        );
        shutdown.shutdown();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn idle_session_reuses_socket_and_does_not_delay_shutdown() {
        use std::io::Write;
        use std::time::{Duration, Instant};
        let server =
            NovaServer::bind("127.0.0.1:0", MemoryBackend::new(), ServerConfig::default()).unwrap();
        let address = server.local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || server.serve());
        let mut socket = TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        for id in 1..=2 {
            let source = if id == 1 {
                "create collection bench"
            } else {
                "bench.insert {x: 1}"
            };
            socket
                .write_all(
                    &encode_request(&Request {
                        request_id: id,
                        auth_token: None,
                        query: source.into(),
                    })
                    .unwrap(),
                )
                .unwrap();
            let response = read_response(&mut socket, 4096).unwrap();
            assert_eq!(response.request_id, id);
            assert!(response.outcome.is_ok());
        }
        let start = Instant::now();
        shutdown.shutdown();
        thread.join().unwrap().unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn authenticated_retry_recovers_a_lost_acknowledgment_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(AuthService::new().unwrap());
        auth.create_user("writer", "sample-password", nova_auth::Role::Admin)
            .unwrap();
        let token = auth
            .authenticate("writer", "sample-password")
            .unwrap()
            .into_string();
        let db = PersistentDatabase::open(dir.path()).unwrap();
        let server = NovaServer::bind_database(
            "127.0.0.1:0",
            db,
            ServerConfig::default(),
            Arc::clone(&auth),
        )
        .unwrap();
        let address = server.local_addr().unwrap();
        let stop = server.shutdown_handle();
        let worker = thread::spawn(move || server.serve());
        assert!(send(address, 1, Some(&token), "create collection bench")
            .outcome
            .is_ok());
        let key = NovaId::new(1, [0; 8]);
        let query = format!(":once {key} bench.insert {{score: 42}}");
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(
                &encode_request(&Request {
                    request_id: 2,
                    auth_token: Some(token.clone()),
                    query: query.clone(),
                })
                .unwrap(),
            )
            .unwrap();
        // Wait for the response to arrive, then close without reading it.
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(stream.peek(&mut [0]).unwrap(), 1);
        drop(stream);
        stop.shutdown();
        worker.join().unwrap().unwrap();
        let db = PersistentDatabase::open(dir.path()).unwrap();
        let server =
            NovaServer::bind_database("127.0.0.1:0", db, ServerConfig::default(), auth).unwrap();
        let address = server.local_addr().unwrap();
        let stop = server.shutdown_handle();
        let worker = thread::spawn(move || server.serve());
        let first = send(address, 3, Some(&token), &query).outcome.unwrap();
        let second = send(address, 4, Some(&token), &query).outcome.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            send(address, 5, Some(&token), ":collections")
                .outcome
                .unwrap(),
            "bench\t1\n"
        );
        assert!(send(
            address,
            6,
            Some(&token),
            &format!(":once {key} bench.insert {{score: 43}}")
        )
        .outcome
        .is_err());
        stop.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn concurrent_writers_do_not_lose_increments() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(AuthService::new().unwrap());
        auth.create_user("writer", "test-password", nova_auth::Role::Admin)
            .unwrap();
        let token = auth
            .authenticate("writer", "test-password")
            .unwrap()
            .into_string();
        let db = PersistentDatabase::open(dir.path()).unwrap();
        let server =
            NovaServer::bind_database("127.0.0.1:0", db, ServerConfig::default(), auth).unwrap();
        let address = server.local_addr().unwrap();
        let stop = server.shutdown_handle();
        let worker = thread::spawn(move || server.serve());
        assert!(send(address, 1, Some(&token), "create collection counters")
            .outcome
            .is_ok());
        assert!(send(address, 2, Some(&token), "counters.insert {value: 0}")
            .outcome
            .is_ok());
        thread::scope(|scoped| {
            for _ in 0..16 {
                let token = &token;
                scoped.spawn(move || {
                    for offset in 0..10 {
                        assert_eq!(
                            send(
                                address,
                                offset,
                                Some(token),
                                "counters.update {} | set value = value + 1"
                            )
                            .outcome
                            .unwrap(),
                            "Updated(1)"
                        );
                    }
                });
            }
        });
        let result = send(address, 3, Some(&token), "counters.get {}")
            .outcome
            .unwrap();
        assert!(result.contains("Int64(160)"));
        stop.shutdown();
        worker.join().unwrap().unwrap();
        let db = PersistentDatabase::open(dir.path()).unwrap();
        let result = db
            .read(&nova_query::parse("counters.get {value == 160}").unwrap())
            .unwrap();
        assert!(matches!(result,ExecutionResult::Documents(docs) if docs.len()==1));
    }

    fn send(
        address: SocketAddr,
        request_id: u64,
        auth_token: Option<&str>,
        query: &str,
    ) -> Response {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(
                &encode_request(&Request {
                    request_id,
                    auth_token: auth_token.map(str::to_owned),
                    query: query.to_owned(),
                })
                .unwrap(),
            )
            .unwrap();
        read_response(&mut stream, 1024 * 1024).unwrap()
    }
}
