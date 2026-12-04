//! `nms-mcp-broker` — Local Multi-Harness MCP Process-Pool Multiplexer Daemon & Stdio Proxy.
//!
//! Usage:
//!   # 1. Start the shared broker daemon
//!   nms-mcp-broker --serve [--socket <broker.sock>] [--db <canonical.sqlite>] [--vault <secrets.json> | --os-keychain]
//!
//!   # 2. Connect any Harness as a standard stdio MCP server (multiplexes onto 1 shared upstream process!)
//!   nms-mcp-broker --connect <broker.sock> --server <name> [--scope <user|project>] [--project-id <id>]
//!
//!   # 3. Inspect live pool stats or shut down cleanly
//!   nms-mcp-broker --stats [--socket <broker.sock>]
//!   nms-mcp-broker --shutdown [--socket <broker.sock>]

use nexus_memory_system_core::ipc::{default_db_path, default_nms_home};
#[cfg(unix)]
use nexus_memory_system_core::mcp_broker::BrokerResponse;
use nexus_memory_system_core::mcp_broker::{
    send_broker_unix, serve_mcp_broker_unix, BrokerRequest, McpBrokerPool,
};
use nexus_memory_system_core::vault::{
    default_private_vault_path, OsKeychainVault, PrivateFileVault, SecretVault,
};
#[cfg(unix)]
use serde_json::Value;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

fn default_broker_socket_path() -> PathBuf {
    for key in [
        "NMS_MCP_BROKER_SOCKET",
        "NEXUS_MEMORY_SYSTEM_MCP_BROKER_SOCKET",
    ] {
        if let Ok(custom) = std::env::var(key) {
            if !custom.trim().is_empty() {
                return PathBuf::from(custom);
            }
        }
    }
    let candidate = default_nms_home().join("run").join("nms-mcp-broker.sock");
    #[cfg(unix)]
    {
        if candidate.to_string_lossy().len() >= 96 {
            let euid = unsafe { libc::geteuid() };
            return PathBuf::from(format!("/tmp/nms-{euid}/nms-mcp-broker.sock"));
        }
    }
    candidate
}

fn print_usage() {
    println!(
        "Usage:
  nms-mcp-broker --serve [--socket <broker.sock>] [--db <canonical.sqlite>] [--vault <path> | --os-keychain] [--max-requests <N>]
  nms-mcp-broker --connect <broker.sock> --server <name> [--scope <user|project>] [--project-id <id>]
  nms-mcp-broker --stats [--socket <broker.sock>]
  nms-mcp-broker --shutdown [--socket <broker.sock>]
  nms-mcp-broker --version"
    );
}

fn main() -> ExitCode {
    let mut mode = String::new();
    let mut socket_path = default_broker_socket_path();
    let mut db_path = default_db_path();
    let mut vault_path: Option<PathBuf> = None;
    let mut use_os_keychain = false;
    let mut server_name = String::new();
    let mut scope = String::from("project");
    let mut project_id = String::new();
    let mut max_requests: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("nms-mcp-broker {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            "--serve" => mode = "serve".into(),
            "--stats" => mode = "stats".into(),
            "--shutdown" => mode = "shutdown".into(),
            "--connect" => {
                mode = "connect".into();
                if let Some(s) = args.next() {
                    socket_path = PathBuf::from(s);
                }
            }
            "--socket" => {
                if let Some(s) = args.next() {
                    socket_path = PathBuf::from(s);
                }
            }
            "--db" => {
                if let Some(d) = args.next() {
                    db_path = PathBuf::from(d);
                }
            }
            "--vault" => {
                vault_path = args.next().map(PathBuf::from);
            }
            "--os-keychain" => use_os_keychain = true,
            "--server" => {
                if let Some(s) = args.next() {
                    server_name = s;
                }
            }
            "--scope" => {
                if let Some(s) = args.next() {
                    scope = s;
                }
            }
            "--project-id" => {
                if let Some(p) = args.next() {
                    project_id = p;
                }
            }
            "--max-requests" => {
                max_requests = args.next().and_then(|v| v.parse::<usize>().ok());
            }
            other => {
                eprintln!("nms-mcp-broker: unknown flag: {other}");
                return ExitCode::from(64);
            }
        }
    }

    match mode.as_str() {
        "serve" => {
            let vault: Arc<dyn SecretVault> = if use_os_keychain {
                Arc::new(OsKeychainVault::new(Some(
                    default_nms_home().join("vault").join("keychain-index.json"),
                )))
            } else {
                let vp =
                    vault_path.unwrap_or_else(|| default_private_vault_path(&default_nms_home()));
                Arc::new(PrivateFileVault::new(vp))
            };
            let pool = Arc::new(McpBrokerPool::new(db_path, vault));
            if let Err(e) = serve_mcp_broker_unix(&socket_path, pool, max_requests) {
                eprintln!("nms-mcp-broker fatal error: {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        "stats" => match send_broker_unix(&socket_path, &BrokerRequest::Stats) {
            Ok(resp) => {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("nms-mcp-broker stats error: {e}");
                ExitCode::from(1)
            }
        },
        "shutdown" => match send_broker_unix(&socket_path, &BrokerRequest::Shutdown) {
            Ok(resp) => {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("nms-mcp-broker shutdown error: {e}");
                ExitCode::from(1)
            }
        },
        "connect" => {
            if server_name.is_empty() {
                eprintln!("nms-mcp-broker --connect requires --server <name>");
                return ExitCode::from(64);
            }
            #[cfg(unix)]
            {
                use std::os::unix::net::UnixStream;
                use std::time::Duration;
                let Ok(mut stream) = UnixStream::connect(&socket_path) else {
                    eprintln!(
                        "nms-mcp-broker: cannot connect to {}",
                        socket_path.display()
                    );
                    return ExitCode::from(1);
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                let mut broker_reader = BufReader::new(stream.try_clone().unwrap());
                let stdin = std::io::stdin();
                let mut stdout = std::io::stdout();
                for line_res in BufReader::new(stdin.lock()).lines() {
                    let Ok(line) = line_res else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    let envelope = BrokerRequest::Rpc {
                        server_name: server_name.clone(),
                        scope: scope.clone(),
                        project_id: project_id.clone(),
                        payload,
                    };
                    let Ok(mut raw) = serde_json::to_vec(&envelope) else {
                        continue;
                    };
                    raw.push(b'\n');
                    if stream.write_all(&raw).is_err() || stream.flush().is_err() {
                        break;
                    }
                    let mut resp_line = String::new();
                    if broker_reader.read_line(&mut resp_line).unwrap_or(0) == 0 {
                        break;
                    }
                    match serde_json::from_str::<BrokerResponse>(resp_line.trim()) {
                        Ok(BrokerResponse::RpcResult { payload: Some(p) }) => {
                            let _ = writeln!(stdout, "{p}");
                            let _ = stdout.flush();
                        }
                        Ok(BrokerResponse::RpcResult { payload: None }) => {}
                        Ok(BrokerResponse::Error { message }) => {
                            eprintln!("nms-mcp-broker error: {message}");
                        }
                        _ => {}
                    }
                }
                ExitCode::SUCCESS
            }
            #[cfg(not(unix))]
            {
                let _ = (&scope, &project_id);
                eprintln!("nms-mcp-broker --connect requires Unix domain socket support");
                ExitCode::from(1)
            }
        }
        _ => {
            print_usage();
            ExitCode::from(64)
        }
    }
}
