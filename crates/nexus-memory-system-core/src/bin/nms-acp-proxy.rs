//! `nms-acp-proxy` — Stdio ACP JSON-RPC 2.0 Pre-Execution Lock Proxy Binary.
//!
//! Usage:
//!   nms-acp-proxy [--socket <nmsd.sock>] --harness <zed|kiro|opencode|goose> -- <agent-cmd> [args...]

use nexus_memory_system_core::acp_proxy::{AcpClientAction, AcpProxyState};
use nexus_memory_system_core::ipc::default_socket_path;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

fn main() -> ExitCode {
    let mut socket_path = default_socket_path();
    let mut harness_id = String::from("zed");
    let mut cmd_args: Vec<String> = Vec::new();
    let mut in_cmd = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if in_cmd {
            cmd_args.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => in_cmd = true,
            "--socket" => {
                if let Some(s) = args.next() {
                    socket_path = PathBuf::from(s);
                }
            }
            "--harness" => {
                if let Some(h) = args.next() {
                    harness_id = h;
                }
            }
            "--version" | "-V" => {
                println!("nms-acp-proxy {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: nms-acp-proxy [--socket <nmsd.sock>] --harness <id> -- <agent_cmd> [args...]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                in_cmd = true;
                cmd_args.push(other.to_string());
            }
        }
    }

    let Some((program, prog_args)) = cmd_args.split_first() else {
        eprintln!("nms-acp-proxy: missing downstream agent command after `--`");
        return ExitCode::from(64);
    };

    let mut child = match Command::new(program)
        .args(prog_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("nms-acp-proxy: failed to spawn '{program}': {err}");
            return ExitCode::from(1);
        }
    };

    let child_pid = child.id();
    let mut child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();

    let state = Arc::new(Mutex::new(AcpProxyState::default()));
    let stdout_lock = Arc::new(Mutex::new(std::io::stdout()));

    // Thread 1: read agent stdout -> release completed leases -> forward to client stdout
    let state_out = Arc::clone(&state);
    let sock_out = socket_path.clone();
    let client_out_a = Arc::clone(&stdout_lock);
    let agent_reader_thread = thread::spawn(move || {
        let reader = BufReader::new(child_stdout);
        for line_res in reader.lines() {
            let Ok(line) = line_res else { break };
            {
                let mut st = state_out.lock().unwrap();
                let _ = st.handle_agent_frame(&line, &sock_out);
            }
            let mut out = client_out_a.lock().unwrap();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    });

    // Main thread: read client stdin -> gate `session/prompt` -> forward or reject with `-32001`
    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin.lock());
    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        let action = {
            let mut st = state.lock().unwrap();
            st.handle_client_frame(&line, &socket_path, &harness_id, child_pid)
        };
        match action {
            AcpClientAction::Forward(fwd) => {
                if writeln!(child_stdin, "{fwd}").is_err() || child_stdin.flush().is_err() {
                    break;
                }
            }
            AcpClientAction::RejectToClient(err_json) => {
                let mut out = stdout_lock.lock().unwrap();
                let _ = writeln!(out, "{err_json}");
                let _ = out.flush();
            }
        }
    }
    drop(child_stdin);
    let _ = agent_reader_thread.join();
    let status = child.wait();
    state.lock().unwrap().release_all_inflight(&socket_path);

    match status {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(_) => ExitCode::from(1),
    }
}
