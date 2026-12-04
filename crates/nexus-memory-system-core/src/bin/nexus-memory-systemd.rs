//! `nexus-memory-systemd` (`nmsd`) — Authoritative Local Single-Source-of-Truth, FIFO Lock Arbiter, Auto-Tail & Bounded GC Daemon.
use nexus_memory_system_core::ipc::{
    default_db_path, default_socket_path, serve_ipc_unix_with_log,
};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut db_path: Option<PathBuf> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut log_file: Option<PathBuf> = None;
    let mut max_requests: Option<usize> = None;
    let mut watch_interval_ms: Option<u64> = Some(500);
    let mut gc_interval_secs: Option<u64> = Some(300);
    let mut eager_sync = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => db_path = args.next().map(PathBuf::from),
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--log-file" => log_file = args.next().map(PathBuf::from),
            "--max-requests" => {
                max_requests = args.next().and_then(|v| v.parse::<usize>().ok());
            }
            "--watch-interval-ms" => {
                let parsed = args.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                watch_interval_ms = if parsed == 0 { None } else { Some(parsed) };
            }
            "--gc-interval-secs" => {
                let parsed = args.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                gc_interval_secs = if parsed == 0 { None } else { Some(parsed) };
            }
            "--eager-sync" => eager_sync = true,
            "--version" | "-V" => {
                println!("nexus-memory-systemd {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: nexus-memory-systemd [--db <canonical.sqlite>] [--socket <nmsd.sock>] [--log-file <nmsd.log>] [--max-requests <N>] [--watch-interval-ms <ms>] [--gc-interval-secs <secs>] [--eager-sync]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("nexus-memory-systemd: unknown flag: {other}");
                return ExitCode::from(64);
            }
        }
    }

    let db = db_path.unwrap_or_else(default_db_path);
    let sock = socket_path.unwrap_or_else(default_socket_path);
    let resolved_log = log_file.or_else(|| {
        db.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|d| d.join("nmsd.log"))
    });
    if let Err(err) = serve_ipc_unix_with_log(
        &db,
        &sock,
        max_requests,
        watch_interval_ms,
        eager_sync,
        gc_interval_secs,
        resolved_log.as_deref(),
    ) {
        eprintln!("nexus-memory-systemd fatal error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
