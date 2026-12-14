#![forbid(unsafe_code)]

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use nova_auth::{AuthService, Role};
use nova_core::error::{NovaError, Result};
use nova_core::NovaId;
use nova_executor::PersistentDatabase;
use nova_server::{NovaServer, ServerConfig};

const USAGE: &str = "Usage: nova-server [--listen IP:PORT] [--data-dir PATH] [--checkpoint]\n\
    Defaults: --listen 127.0.0.1:7400 --data-dir ./nova-data\n\
    Set NOVADB_ADMIN_TOKEN to a randomly generated 64-digit hex bearer token.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let mut listen = SocketAddr::from(([127, 0, 0, 1], 7400));
    let mut directory = PathBuf::from("nova-data");
    let mut checkpoint = false;
    let mut args = env::args_os().skip(1);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--listen") => {
                listen = args
                    .next()
                    .and_then(|value| value.to_str()?.parse().ok())
                    .ok_or_else(|| {
                        NovaError::InvalidArgument("--listen requires IP:PORT".to_owned())
                    })?;
            }
            Some("--checkpoint") => checkpoint = true,
            Some("--data-dir") => {
                directory = args
                    .next()
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        NovaError::InvalidArgument("--data-dir requires a path".to_owned())
                    })?;
            }
            _ => {
                return Err(NovaError::InvalidArgument(format!(
                    "unknown argument {flag:?}"
                )))
            }
        }
    }

    if checkpoint {
        PersistentDatabase::open(&directory)?.checkpoint()?;
        println!("Checkpoint written for {}", directory.display());
        return Ok(());
    }
    let token = env::var("NOVADB_ADMIN_TOKEN").map_err(|_| {
        NovaError::Auth("set NOVADB_ADMIN_TOKEN before starting the server".to_owned())
    })?;
    let auth = Arc::new(AuthService::new()?);
    auth.create_user("operator", &NovaId::generate()?.to_string(), Role::Admin)?;
    auth.register_session("operator", &token)?;
    let database = PersistentDatabase::open(&directory)?;
    let server = NovaServer::bind_database(listen, database, ServerConfig::default(), auth)?;
    let shutdown = server.shutdown_handle();
    ctrlc::set_handler(move || shutdown.shutdown()).map_err(|error| {
        NovaError::Internal(format!("cannot register shutdown handler: {error}"))
    })?;
    println!(
        "NovaDB listening on {} using {}",
        server.local_addr()?,
        directory.display()
    );
    server.serve()
}
