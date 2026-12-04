//! Comprehensive E2E Suite for Concurrent Single & Transactional Batch File Operations (`nexus.file-ops.v1`):
//! 1. Single/sequential ops: create, update (full + unique/replace-all patch), upsert, rename, delete, mkdir, binary base64.
//! 2. Atomic batch (2PC): dry-run preview, mixed mkdir+create+update+rename+delete commit,
//!    Phase-1 CAS conflict abort (zero disk writes), duplicate target guard, and Phase-2 mid-commit
//!    fault-injected full reverse rollback (byte-for-byte restoration + zero temp leftovers).
//! 3. Best-effort batch: independent per-file CAS, partial failure preservation, exact `current_sha256`
//!    reporting, and targeted retry of failed subset.
//! 4. True multi-thread OS concurrency: disjoint parallel batches + 4-way CAS contention loop with zero lost updates.
//! 5. Security hardening: `..` traversal, out-of-workspace absolute path, root protection, symlink escape defense.
//! 6. Real `nexus` CLI black-box (`file-op`, `file-batch`, exit codes 0/1/2, `--stdin`, `--dry-run`,
//!    `--via-daemon`, and zero-secret `--session-id` audit trail in `nexusd`).

use nexus_memory_system_core::file_ops::{
    execute_batch, execute_batch_with_commit_hook, execute_single_op,
    sha256_bytes_hex as sha256_hex, BatchFileRequest, BatchMode, BatchStatus, FileOpKind,
    FileOpRequest, FileOpStatus,
};
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::store::EventStore;
use nexus_memory_system_core::time_util::now_epoch_ms;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-fops-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    if cfg!(unix) {
        PathBuf::from(format!("/tmp/nxmfops-{tag}-{}.sock", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("nxmfops-{tag}-{}.sock", std::process::id()))
    }
}

fn op_base(op: FileOpKind, path: &str) -> FileOpRequest {
    FileOpRequest {
        op,
        path: path.into(),
        destination: None,
        content: None,
        content_base64: None,
        old_text: None,
        new_text: None,
        replace_all: false,
        expected_sha256: None,
        expected_dest_sha256: None,
        overwrite: false,
        create_parents: true,
        ignore_missing: false,
    }
}

fn assert_no_temp_leftovers(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(
            !name.starts_with(".nexus-tx-"),
            "stray temp staging file left behind: {}",
            p.display()
        );
        if p.is_dir() {
            assert_no_temp_leftovers(&p);
        }
    }
}

struct DaemonGuard {
    child: Child,
    sock: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = send_ipc_unix(&self.sock, &IpcRequest::Shutdown);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.sock);
    }
}

fn spawn_nexusd(db: &Path, sock: &Path) -> DaemonGuard {
    let _ = fs::remove_file(sock);
    let bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let child = Command::new(bin)
        .args([
            "--db",
            &db.to_string_lossy(),
            "--socket",
            &sock.to_string_lossy(),
            "--watch-interval-ms",
            "0",
            "--gc-interval-secs",
            "0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nexusd");
    let guard = DaemonGuard {
        child,
        sock: sock.to_path_buf(),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(IpcResponse::Pong { .. }) = send_ipc_unix(sock, &IpcRequest::Ping) {
            return guard;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("nexusd not ready within 15s at {}", sock.display());
}

#[test]
fn single_sequential_ops_cover_create_update_patch_upsert_rename_delete_mkdir_and_binary() {
    let ws = tmp_dir("single");

    // 1. Mkdir (create + idempotent skip)
    let mk1 = execute_single_op(&ws, &op_base(FileOpKind::Mkdir, "src/nested"), false);
    assert_eq!(mk1.status, FileOpStatus::Applied);
    assert!(ws.join("src/nested").is_dir());
    let mk2 = execute_single_op(&ws, &op_base(FileOpKind::Mkdir, "src/nested"), false);
    assert_eq!(mk2.status, FileOpStatus::Skipped);

    // 2. Create new file + refuse duplicate create without overwrite
    let mut c1 = op_base(FileOpKind::Create, "src/nested/app.rs");
    c1.content = Some("fn a() {}\nfn a() {}\n".into());
    let c1_res = execute_single_op(&ws, &c1, false);
    assert_eq!(c1_res.status, FileOpStatus::Applied);
    let sha_v1 = c1_res.after_sha256.clone().unwrap();

    let dup = execute_single_op(&ws, &c1, false);
    assert_eq!(dup.status, FileOpStatus::Failed);
    assert_eq!(dup.error_code.as_deref(), Some("already_exists"));
    assert_eq!(dup.current_sha256.as_deref(), Some(sha_v1.as_str()));

    // 3. Targeted patch: ambiguous_match refused unless replace_all = true
    let mut amb = op_base(FileOpKind::Update, "src/nested/app.rs");
    amb.old_text = Some("fn a()".into());
    amb.new_text = Some("fn b()".into());
    let amb_res = execute_single_op(&ws, &amb, false);
    assert_eq!(amb_res.status, FileOpStatus::Failed);
    assert_eq!(amb_res.error_code.as_deref(), Some("ambiguous_match"));

    amb.replace_all = true;
    amb.expected_sha256 = Some(sha_v1.clone());
    let patch_res = execute_single_op(&ws, &amb, false);
    assert_eq!(patch_res.status, FileOpStatus::Applied);
    assert_eq!(
        fs::read_to_string(ws.join("src/nested/app.rs")).unwrap(),
        "fn b() {}\nfn b() {}\n"
    );
    let sha_v2 = patch_res.after_sha256.unwrap();

    // 4. Stale CAS rejected with current_sha256
    let mut stale = op_base(FileOpKind::Update, "src/nested/app.rs");
    stale.content = Some("stale overwrite".into());
    stale.expected_sha256 = Some(sha_v1);
    let stale_res = execute_single_op(&ws, &stale, false);
    assert_eq!(stale_res.status, FileOpStatus::Failed);
    assert_eq!(
        stale_res.error_code.as_deref(),
        Some("concurrent_modification")
    );
    assert_eq!(stale_res.current_sha256.as_deref(), Some(sha_v2.as_str()));

    // 5. Upsert binary via content_base64 (`\x00\x01\x02\xff` -> "AAEC/w==")
    let mut bin_op = op_base(FileOpKind::Upsert, "assets/blob.bin");
    bin_op.content_base64 = Some("AAEC/w==".into());
    bin_op.expected_sha256 = Some("absent".into());
    let bin_res = execute_single_op(&ws, &bin_op, false);
    assert_eq!(bin_res.status, FileOpStatus::Applied);
    assert_eq!(
        fs::read(ws.join("assets/blob.bin")).unwrap(),
        vec![0x00, 0x01, 0x02, 0xff]
    );

    // 6. Rename with CAS
    let mut mv = op_base(FileOpKind::Rename, "src/nested/app.rs");
    mv.destination = Some("src/moved/app_v2.rs".into());
    mv.expected_sha256 = Some(sha_v2.clone());
    let mv_res = execute_single_op(&ws, &mv, false);
    assert_eq!(mv_res.status, FileOpStatus::Applied);
    assert!(!ws.join("src/nested/app.rs").exists());
    assert_eq!(
        fs::read_to_string(ws.join("src/moved/app_v2.rs")).unwrap(),
        "fn b() {}\nfn b() {}\n"
    );

    // 7. Delete with CAS + idempotent ignore_missing
    let mut del = op_base(FileOpKind::Delete, "src/moved/app_v2.rs");
    del.expected_sha256 = Some(sha_v2);
    let del_res = execute_single_op(&ws, &del, false);
    assert_eq!(del_res.status, FileOpStatus::Applied);
    assert!(!ws.join("src/moved/app_v2.rs").exists());

    let mut del_idem = op_base(FileOpKind::Delete, "src/moved/app_v2.rs");
    del_idem.ignore_missing = true;
    let del_idem_res = execute_single_op(&ws, &del_idem, false);
    assert_eq!(del_idem_res.status, FileOpStatus::Skipped);

    assert_no_temp_leftovers(&ws);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn atomic_batch_dry_run_happy_commit_phase1_abort_and_phase2_full_rollback() {
    let ws = tmp_dir("atomic");

    // Seed workspace
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/lib.rs"), "// root\npub mod old;\n").unwrap();
    fs::write(ws.join("src/old.rs"), "pub fn legacy() -> u32 { 1 }\n").unwrap();
    fs::write(ws.join("src/drop_me.rs"), "obsolete\n").unwrap();
    fs::write(
        ws.join("src/dest_existing.rs"),
        "existing destination bytes\n",
    )
    .unwrap();

    let lib_sha = sha256_hex(b"// root\npub mod old;\n");
    let old_sha = sha256_hex(b"pub fn legacy() -> u32 { 1 }\n");
    let drop_sha = sha256_hex(b"obsolete\n");

    let build_mixed_ops = || {
        let mut op0 = op_base(FileOpKind::Mkdir, "src/new_pkg");
        let mut op1 = op_base(FileOpKind::Create, "src/new_pkg/mod.rs");
        op1.content = Some("pub const V: u32 = 2;\n".into());
        let mut op2 = op_base(FileOpKind::Update, "src/lib.rs");
        op2.old_text = Some("pub mod old;".into());
        op2.new_text = Some("pub mod new_pkg;".into());
        op2.expected_sha256 = Some(lib_sha.clone());
        let mut op3 = op_base(FileOpKind::Delete, "src/drop_me.rs");
        op3.expected_sha256 = Some(drop_sha.clone());
        let mut op4 = op_base(FileOpKind::Rename, "src/old.rs");
        op4.destination = Some("src/dest_existing.rs".into());
        op4.overwrite = true;
        op4.expected_sha256 = Some(old_sha.clone());
        let mut op5 = op_base(FileOpKind::Upsert, "README.md");
        op5.content = Some("# Refactored\n".into());
        op0.create_parents = true;
        vec![op0, op1, op2, op3, op4, op5]
    };

    // 1. Dry-run validates every op with ZERO disk mutations
    let dry = execute_batch(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::Atomic,
            dry_run: true,
            ops: build_mixed_ops(),
        },
    );
    assert_eq!(dry.status, BatchStatus::DryRun);
    assert_eq!(dry.succeeded_count, 6);
    assert_eq!(dry.failed_count, 0);
    assert!(!ws.join("src/new_pkg").exists());
    assert!(ws.join("src/drop_me.rs").exists());
    assert_eq!(
        fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "// root\npub mod old;\n"
    );

    // 2. Phase-1 preflight CAS conflict aborts ENTIRE batch with zero disk writes
    let mut bad_ops = build_mixed_ops();
    bad_ops[2].expected_sha256 = Some("0".repeat(64));
    let aborted = execute_batch(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::Atomic,
            dry_run: false,
            ops: bad_ops,
        },
    );
    assert_eq!(aborted.status, BatchStatus::Aborted);
    assert!(!aborted.rolled_back);
    assert_eq!(aborted.failed_count, 1);
    assert_eq!(
        aborted.results[2].error_code.as_deref(),
        Some("concurrent_modification")
    );
    assert_eq!(
        aborted.results[2].current_sha256.as_deref(),
        Some(lib_sha.as_str())
    );
    assert!(!ws.join("src/new_pkg").exists());
    assert!(ws.join("src/drop_me.rs").exists());
    assert!(!ws.join("README.md").exists());
    assert_no_temp_leftovers(&ws);

    // 3. Duplicate conflicting target in one atomic batch rejected pre-flight
    let mut dup1 = op_base(FileOpKind::Update, "src/lib.rs");
    dup1.content = Some("a".into());
    let dup2 = op_base(FileOpKind::Delete, "src/lib.rs");
    let dup_rep = execute_batch(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::Atomic,
            dry_run: false,
            ops: vec![dup1, dup2],
        },
    );
    assert_eq!(dup_rep.status, BatchStatus::Aborted);
    assert_eq!(
        dup_rep.results[1].error_code.as_deref(),
        Some("duplicate_target_path")
    );

    // 4. Phase-2 mid-commit fault injection RIGHT BEFORE op #5 commits
    //    (after mkdir + create + update + delete + rename-with-overwrite HAVE ALREADY COMMITTED!):
    //    Must unwind 100% cleanly in strict reverse order, leaving disk byte-for-byte identical!
    let rb = execute_batch_with_commit_hook(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::Atomic,
            dry_run: false,
            ops: build_mixed_ops(),
        },
        |idx, _| {
            if idx == 5 {
                Err("simulated disk full during final commit".into())
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(rb.status, BatchStatus::RolledBack);
    assert!(rb.rolled_back);
    assert!(
        rb.rollback_errors.is_empty(),
        "unexpected rollback errors: {:?}",
        rb.rollback_errors
    );
    assert_eq!(rb.results[0].status, FileOpStatus::RolledBack);
    assert_eq!(rb.results[1].status, FileOpStatus::RolledBack);
    assert_eq!(rb.results[2].status, FileOpStatus::RolledBack);
    assert_eq!(rb.results[3].status, FileOpStatus::RolledBack);
    assert_eq!(rb.results[4].status, FileOpStatus::RolledBack);
    assert_eq!(rb.results[5].status, FileOpStatus::Failed);

    // Verify exact byte-for-byte restoration of EVERY file & directory!
    assert!(!ws.join("src/new_pkg/mod.rs").exists());
    assert!(!ws.join("src/new_pkg").exists());
    assert_eq!(
        fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "// root\npub mod old;\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/drop_me.rs")).unwrap(),
        "obsolete\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/old.rs")).unwrap(),
        "pub fn legacy() -> u32 { 1 }\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/dest_existing.rs")).unwrap(),
        "existing destination bytes\n"
    );
    assert!(!ws.join("README.md").exists());
    assert_no_temp_leftovers(&ws);

    // 5. Real atomic commit succeeds cleanly end-to-end
    let ok = execute_batch(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::Atomic,
            dry_run: false,
            ops: build_mixed_ops(),
        },
    );
    assert_eq!(ok.status, BatchStatus::Committed);
    assert!(!ok.rolled_back);
    assert_eq!(ok.succeeded_count, 6);
    assert_eq!(ok.failed_count, 0);
    assert_eq!(
        fs::read_to_string(ws.join("src/new_pkg/mod.rs")).unwrap(),
        "pub const V: u32 = 2;\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "// root\npub mod new_pkg;\n"
    );
    assert!(!ws.join("src/drop_me.rs").exists());
    assert!(!ws.join("src/old.rs").exists());
    assert_eq!(
        fs::read_to_string(ws.join("src/dest_existing.rs")).unwrap(),
        "pub fn legacy() -> u32 { 1 }\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("README.md")).unwrap(),
        "# Refactored\n"
    );
    assert_no_temp_leftovers(&ws);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn best_effort_batch_preserves_succeeded_files_reports_conflicts_and_allows_targeted_retry() {
    let ws = tmp_dir("best-effort");
    fs::write(ws.join("shared.txt"), "v2-written-by-peer\n").unwrap();
    fs::write(ws.join("already.txt"), "stay-put\n").unwrap();
    fs::write(ws.join("obsolete.txt"), "bye\n").unwrap();
    let live_shared_sha = sha256_hex(b"v2-written-by-peer\n");

    let mut op0 = op_base(FileOpKind::Create, "new_a.txt");
    op0.content = Some("alpha\n".into());
    let mut op1 = op_base(FileOpKind::Create, "new_b.txt");
    op1.content = Some("beta\n".into());
    let mut op2 = op_base(FileOpKind::Update, "shared.txt");
    op2.content = Some("v3-from-me\n".into());
    op2.expected_sha256 = Some(sha256_hex(b"v1-stale\n")); // triggers concurrent_modification
    let mut op3 = op_base(FileOpKind::Create, "already.txt");
    op3.content = Some("clash\n".into()); // triggers already_exists
    let op4 = op_base(FileOpKind::Delete, "obsolete.txt");

    let rep = execute_batch(
        &ws,
        &BatchFileRequest {
            mode: BatchMode::BestEffort,
            dry_run: false,
            ops: vec![op0, op1, op2, op3, op4],
        },
    );
    assert_eq!(rep.status, BatchStatus::PartialFailure);
    assert!(!rep.rolled_back);
    assert_eq!(rep.succeeded_count, 3);
    assert_eq!(rep.failed_count, 2);
    assert_eq!(
        rep.succeeded_paths,
        vec!["new_a.txt", "new_b.txt", "obsolete.txt"]
    );
    assert_eq!(rep.failed_paths, vec!["shared.txt", "already.txt"]);
    assert_eq!(
        rep.results[2].error_code.as_deref(),
        Some("concurrent_modification")
    );
    assert_eq!(
        rep.results[2].current_sha256.as_deref(),
        Some(live_shared_sha.as_str())
    );
    assert_eq!(rep.results[3].error_code.as_deref(), Some("already_exists"));

    // Succeeded files remained committed!
    assert_eq!(fs::read_to_string(ws.join("new_a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(ws.join("new_b.txt")).unwrap(), "beta\n");
    assert!(!ws.join("obsolete.txt").exists());
    assert_eq!(
        fs::read_to_string(ws.join("shared.txt")).unwrap(),
        "v2-written-by-peer\n"
    );

    // Caller retries ONLY the conflicted file using the returned `current_sha256`
    let mut retry = op_base(FileOpKind::Update, "shared.txt");
    retry.content = Some("v3-merged-cleanly\n".into());
    retry.expected_sha256 = rep.results[2].current_sha256.clone();
    let retry_res = execute_single_op(&ws, &retry, false);
    assert_eq!(retry_res.status, FileOpStatus::Applied);
    assert_eq!(
        fs::read_to_string(ws.join("shared.txt")).unwrap(),
        "v3-merged-cleanly\n"
    );

    assert_no_temp_leftovers(&ws);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn concurrent_os_threads_run_parallel_disjoint_batches_and_safe_cas_contention() {
    let ws = Arc::new(tmp_dir("concurrency"));
    fs::write(ws.join("counter.txt"), "0").unwrap();

    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    // 4 threads performing disjoint 10-file atomic batches concurrently
    for tid in 0..4usize {
        let ws_c = Arc::clone(&ws);
        let bar_c = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar_c.wait();
            let mut ops = Vec::new();
            for i in 0..10usize {
                let mut c = op_base(FileOpKind::Create, &format!("worker_{tid}/file_{i}.rs"));
                c.content = Some(format!("pub const W{tid}_F{i}: usize = {i};\n"));
                ops.push(c);
            }
            let rep = execute_batch(
                &ws_c,
                &BatchFileRequest {
                    mode: BatchMode::Atomic,
                    dry_run: false,
                    ops,
                },
            );
            assert_eq!(rep.status, BatchStatus::Committed);
            assert_eq!(rep.succeeded_count, 10);
        }));
    }

    // 4 threads racing to increment the exact same file 8 times each via optimistic CAS
    // (proving zero lost updates and zero torn writes under concurrent contention!)
    for _ in 0..4usize {
        let ws_c = Arc::clone(&ws);
        let bar_c = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar_c.wait();
            for _ in 0..8usize {
                loop {
                    let raw = fs::read(ws_c.join("counter.txt")).unwrap();
                    let cur_sha = sha256_hex(&raw);
                    let cur_val: usize = String::from_utf8(raw).unwrap().trim().parse().unwrap();
                    let mut upd = op_base(FileOpKind::Update, "counter.txt");
                    upd.content = Some((cur_val + 1).to_string());
                    upd.expected_sha256 = Some(cur_sha);
                    let res = execute_single_op(&ws_c, &upd, false);
                    if res.status == FileOpStatus::Applied {
                        break;
                    }
                    // Under Windows sharing violation or CAS mismatch, retry cleanly!
                    assert!(
                        matches!(
                            res.error_code.as_deref(),
                            Some("concurrent_modification") | Some("io_error")
                        ),
                        "unexpected contention error: {res:?}"
                    );
                    thread::yield_now();
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(fs::read_to_string(ws.join("counter.txt")).unwrap(), "32");
    for tid in 0..4usize {
        for i in 0..10usize {
            assert!(ws.join(format!("worker_{tid}/file_{i}.rs")).is_file());
        }
    }
    assert_no_temp_leftovers(&ws);
    let _ = fs::remove_dir_all(ws.as_ref());
}

#[test]
fn security_workspace_containment_blocks_traversal_and_symlink_escapes() {
    let root = tmp_dir("sec-parent");
    let ws = root.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let outside = root.join("secret_outside.txt");
    fs::write(&outside, "DO_NOT_TOUCH\n").unwrap();

    // 1. Relative `..` traversal blocked
    let mut trav = op_base(FileOpKind::Upsert, "../secret_outside.txt");
    trav.content = Some("PWNED".into());
    let r1 = execute_single_op(&ws, &trav, false);
    assert_eq!(r1.status, FileOpStatus::Failed);
    assert_eq!(r1.error_code.as_deref(), Some("path_escape"));

    // 2. Absolute path outside workspace blocked
    let mut abs = op_base(FileOpKind::Delete, &outside.to_string_lossy());
    abs.ignore_missing = false;
    let r2 = execute_single_op(&ws, &abs, false);
    assert_eq!(r2.status, FileOpStatus::Failed);
    assert_eq!(r2.error_code.as_deref(), Some("path_escape"));

    // 3. Operating on workspace root itself blocked
    let r3 = execute_single_op(&ws, &op_base(FileOpKind::Delete, "."), false);
    assert_eq!(r3.status, FileOpStatus::Failed);
    assert_eq!(r3.error_code.as_deref(), Some("invalid_path"));

    // 4. Symlink inside workspace pointing outside blocked on write (Unix)
    #[cfg(unix)]
    {
        let link = ws.join("evil_link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let mut sym_w = op_base(FileOpKind::Update, "evil_link.txt");
        sym_w.content = Some("OVERWRITTEN_VIA_SYMLINK".into());
        let r4 = execute_single_op(&ws, &sym_w, false);
        assert_eq!(r4.status, FileOpStatus::Failed);
        assert_eq!(r4.error_code.as_deref(), Some("path_escape"));
    }

    assert_eq!(fs::read_to_string(&outside).unwrap(), "DO_NOT_TOUCH\n");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_nexus_cli_file_op_file_batch_exit_codes_and_daemon_ipc_audit_e2e() {
    let root = tmp_dir("cli-fops");
    let ws = root.join("repo");
    fs::create_dir_all(&ws).unwrap();
    let db = root.join("canonical.sqlite");
    let sock = short_sock("cli");
    let _daemon = spawn_nexusd(&db, &sock);
    let bin = env!("CARGO_BIN_EXE_nexus-memory-system");

    let secret_payload = "sk-proj-DO_NOT_LOG_TO_SQLITE_1234567890abcdef";

    // 1. CLI single `file-op` create + audit logged to `nexusd` (ZERO secret content in SQLite!)
    let out1 = Command::new(bin)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "file-op",
            "--workspace",
            &ws.to_string_lossy(),
            "--op",
            "create",
            "--path",
            "config/app.env",
            "--content",
            secret_payload,
            "--session-id",
            "sess-rwi-fileops",
        ])
        .output()
        .expect("run nexus file-op");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let rep1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(rep1["status"], "committed");
    assert_eq!(
        fs::read_to_string(ws.join("config/app.env")).unwrap(),
        secret_payload
    );

    // 2. CLI `file-batch --mode best_effort --stdin` -> partial failure returns exit code 2!
    let batch_json = json!({
        "ops": [
            { "op": "create", "path": "a.rs", "content": "pub const A: i32 = 1;\n" },
            { "op": "update", "path": "missing.rs", "content": "nope" },
            { "op": "create", "path": "b.rs", "content": "pub const B: i32 = 2;\n" }
        ]
    });
    let mut child = Command::new(bin)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "file-batch",
            "--workspace",
            &ws.to_string_lossy(),
            "--mode",
            "best_effort",
            "--stdin",
            "--session-id",
            "sess-rwi-fileops",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nexus file-batch");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(batch_json.to_string().as_bytes())
        .unwrap();
    let out2 = child.wait_with_output().unwrap();
    assert_eq!(out2.status.code(), Some(2));
    let rep2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(rep2["status"], "partial_failure");
    assert_eq!(rep2["succeeded_count"], 2);
    assert_eq!(rep2["failed_count"], 1);
    assert!(ws.join("a.rs").is_file());
    assert!(ws.join("b.rs").is_file());

    // 3. CLI `--via-daemon` IPC atomic batch (rename + delete)
    let ipc_batch = json!([
        { "op": "rename", "path": "a.rs", "destination": "src/a_moved.rs" },
        { "op": "delete", "path": "b.rs" }
    ]);
    let mut child3 = Command::new(bin)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "file-batch",
            "--workspace",
            &ws.to_string_lossy(),
            "--mode",
            "atomic",
            "--via-daemon",
            "--stdin",
            "--session-id",
            "sess-rwi-fileops",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nexus file-batch --via-daemon");
    child3
        .stdin
        .as_mut()
        .unwrap()
        .write_all(ipc_batch.to_string().as_bytes())
        .unwrap();
    let out3 = child3.wait_with_output().unwrap();
    assert!(
        out3.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    assert!(ws.join("src/a_moved.rs").is_file());
    assert!(!ws.join("b.rs").exists());

    // 4. Verify EventStore recorded 3 compact `file_ops.executed` audit events with ZERO secret leakage!
    let store = EventStore::open(&db).unwrap();
    let events = store.list_session("sess-rwi-fileops").unwrap();
    assert_eq!(events.len(), 3);
    for ev in &events {
        assert_eq!(ev.event_type, "message.appended");
        assert_eq!(
            ev.payload.get("kind").and_then(Value::as_str),
            Some("file_ops.executed")
        );
        let serialized = serde_json::to_string(ev).unwrap();
        assert!(
            !serialized.contains(secret_payload),
            "raw secret content must NEVER be written to file_ops audit events!"
        );
    }

    drop(_daemon);
    let _ = fs::remove_dir_all(&root);
}
